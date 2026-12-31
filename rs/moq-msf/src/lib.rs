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

/// Test support for the `fuzz/` harness: the target body and its seeds.
#[cfg(any(test, feature = "_fuzz"))]
pub mod fuzz;

/// The default track name for the MSF catalog.
pub const DEFAULT_NAME: &str = "catalog";

/// Maximum serialized catalog bytes, as for a hang catalog.
const MAX_BYTES: usize = 1024 * 1024;

/// Maximum renditions, as for a hang catalog: the tracks with a role, less any MPEG-TS multiplex,
/// which carries the others rather than adding one.
const MAX_RENDITIONS: usize = 256;

/// Maximum initData bytes summed across resolved tracks, which may share one entry.
const MAX_INIT_BYTES: usize = 32 * 1024 * 1024;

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
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub namespace: Option<String>,

	/// Packaging mode.
	pub packaging: Packaging,

	/// MPEG-2 TS carriage mode, such as `unmodified-program` or `unmodified-multiplex`.
	#[serde_as(as = "NotNull")]
	#[serde(default, rename = "mpeg2tsMode")]
	pub mpeg2ts_mode: Option<String>,

	/// MPEG-2 TS source packet size in bytes.
	#[serde_as(as = "NotNull")]
	#[serde(default, rename = "mpeg2tsPacketSize")]
	pub mpeg2ts_packet_size: Option<u16>,

	/// MPEG-2 TS program number, or the reference program of a multiplex.
	#[serde_as(as = "NotNull")]
	#[serde(default, rename = "mpeg2tsProgramNumber")]
	pub mpeg2ts_program_number: Option<u16>,

	/// PID carrying the reference program clock.
	#[serde_as(as = "NotNull<Pid>")]
	#[serde(default, rename = "mpeg2tsPcrPid")]
	pub mpeg2ts_pcr_pid: Option<u16>,

	/// Whether every group's first object contains a random access point.
	#[serde_as(as = "NotNull")]
	#[serde(default, rename = "mpeg2tsRandomAccess")]
	pub mpeg2ts_random_access: Option<bool>,

	/// MPEG-2 TS stuffing target in bits per second, for derived tracks.
	#[serde_as(as = "NotNull<Safe>")]
	#[serde(default, rename = "mpeg2tsMuxRate")]
	pub mpeg2ts_mux_rate: Option<u64>,

	/// Whether new objects will be appended.
	///
	/// draft-00 marks this required, but its own examples omit it on
	/// `mediatimeline`/`eventtimeline` tracks, so we default to `false` when
	/// absent rather than reject the whole catalog.
	#[serde(default)]
	pub is_live: bool,

	/// Content role.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub role: Option<Role>,

	/// A human-readable label for the track.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub label: Option<String>,

	/// The BCP-47 language tag of the track.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub lang: Option<String>,

	/// WebCodecs codec string.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub codec: Option<String>,

	/// Video frame width in pixels.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub width: Option<u32>,

	/// Video frame height in pixels.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub height: Option<u32>,

	/// Video frame rate.
	#[serde_as(as = "NotNull<Framerate>")]
	#[serde(default)]
	pub framerate: Option<f64>,

	/// Audio sample rate in Hz.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub samplerate: Option<u32>,

	/// Audio channel configuration.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub channel_config: Option<String>,

	/// Bitrate in bits per second.
	#[serde_as(as = "NotNull<Safe>")]
	#[serde(default)]
	pub bitrate: Option<u64>,

	/// Resolved base64 initialization data, shared by tracks with the same `initRef`.
	///
	/// On the wire this is carried indirectly through draft-01's `initDataList` +
	/// `initRef`; [`Catalog`] (de)serialization resolves it so callers always see
	/// the inline payload here. draft-00's inline `initData` is also accepted.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub init_data: Option<Arc<str>>,

	/// Wire-only pointer into the catalog's `initDataList` (draft-01). Populated
	/// only while (de)serializing; resolved into `init_data` on parse and never
	/// surfaced to callers.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	init_ref: Option<String>,

	/// Render group for synchronized playback.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub render_group: Option<u32>,

	/// Alternate group for quality switching.
	#[serde_as(as = "NotNull")]
	#[serde(default)]
	pub alt_group: Option<u32>,

	/// Maximum SAP starting type for groups (CMSF 3.5.2).
	/// A value of 1 means every group starts with a closed-GOP IDR.
	// Explicit rename to lock the wire name independent of rename_all.
	#[serde_as(as = "NotNull")]
	#[serde(default, rename = "maxGrpSapStartingType")]
	pub max_grp_sap_starting_type: Option<u8>,

	/// Maximum SAP starting type for objects (CMSF 3.5.2).
	/// A value of 1 means every object starts with a closed-GOP IDR.
	// Explicit rename to lock the wire name independent of rename_all.
	#[serde_as(as = "NotNull")]
	#[serde(default, rename = "maxObjSapStartingType")]
	pub max_obj_sap_starting_type: Option<u8>,

	/// Jitter (non-standard extension; not in the MSF/CMSF drafts).
	///
	/// Serialized as a JSON number of milliseconds from 0 to 2^53 - 1, matching the hang catalog.
	#[serde_as(as = "NotNull<Millis>")]
	#[serde(default)]
	pub jitter: Option<Duration>,

	/// How far this rendition trails the broadcast's earliest rendition (non-standard
	/// extension; not in the MSF/CMSF drafts).
	///
	/// Serialized as a JSON number of milliseconds, matching [`jitter`](Self::jitter). Absent on
	/// the earliest rendition. A consumer holds `delay + jitter` and does not subtract one
	/// rendition's `delay` from another's.
	#[serde_as(as = "NotNull<Millis>")]
	#[serde(default)]
	pub delay: Option<Duration>,

	/// The longest any group of this track lasts (draft-ietf-moq-msf-02 §5.2.26).
	///
	/// A JSON number of milliseconds from 0 to 2^53 - 1, fractions allowed. Written as whole
	/// milliseconds rounded up, so the advertised maximum never understates a group.
	#[serde_as(as = "NotNull<MillisCeil>")]
	#[serde(default, rename = "maxGroupDuration")]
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

	/// Serialize the MSF catalog to a JSON string, refusing one over 1 MiB, 256 renditions, or 32 MiB
	/// of init data summed across tracks.
	pub fn to_json(&self) -> Result<String, serde_json::Error> {
		let json = serde_json::to_string(self)?;
		if json.len() > MAX_BYTES {
			return Err(serde::ser::Error::custom(format!(
				"MSF catalog exceeds {MAX_BYTES} serialized bytes"
			)));
		}
		Ok(json)
	}
}

impl<E: CatalogExt> FromStr for Catalog<E> {
	type Err = serde_json::Error;

	/// Deserialize an MSF catalog from a JSON string, refusing one over 1 MiB, 256 renditions, or 32 MiB
	/// of init data summed across tracks.
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		// A catalog is peer input: refuse an oversized one before parsing any of it.
		if s.len() > MAX_BYTES {
			return Err(serde::de::Error::custom(format!(
				"MSF catalog exceeds {MAX_BYTES} serialized bytes"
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

/// The largest integer a JSON number carries exactly, bounding every integer wider than 32 bits and
/// every duration in milliseconds.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// A [`serde_with`] adapter for an optional member that is absent or holds a value, never `null`.
///
/// serde reads `null` as `None`, but `@moq/msf` and the hang catalog refuse it. Pair it with
/// `#[serde(default)]` so an absent member is still `None`.
struct NotNull<T = serde_with::Same>(std::marker::PhantomData<T>);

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

/// Refuse an integer over [`MAX_SAFE_INTEGER`].
fn check_safe(value: u64) -> Result<u64, String> {
	if value > MAX_SAFE_INTEGER {
		return Err(format!("integer {value} exceeds 2^53 - 1"));
	}
	Ok(value)
}

/// A [`serde_with`] adapter for an integer from 0 to [`MAX_SAFE_INTEGER`].
struct Safe;

impl serde_with::SerializeAs<u64> for Safe {
	fn serialize_as<S: serde::Serializer>(source: &u64, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_u64(check_safe(*source).map_err(serde::ser::Error::custom)?)
	}
}

impl<'de> serde_with::DeserializeAs<'de, u64> for Safe {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
		check_safe(u64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
	}
}

/// Refuse a PID that can't carry a clock: 0 is the PAT and 0x1fff the null packet.
fn check_pid(pid: u16) -> Result<u16, String> {
	if !(1..=0x1ffe).contains(&pid) {
		return Err(format!("invalid MPEG-TS PID {pid}"));
	}
	Ok(pid)
}

/// A [`serde_with`] adapter for an MPEG-TS PID from 1 to 8190.
struct Pid;

impl serde_with::SerializeAs<u16> for Pid {
	fn serialize_as<S: serde::Serializer>(source: &u16, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_u16(check_pid(*source).map_err(serde::ser::Error::custom)?)
	}
}

/// A finite, positive video frame rate.
struct Framerate;

impl serde_with::SerializeAs<f64> for Framerate {
	fn serialize_as<S: serde::Serializer>(source: &f64, serializer: S) -> Result<S::Ok, S::Error> {
		if source.is_finite() && *source > 0.0 {
			serializer.serialize_f64(*source)
		} else {
			Err(serde::ser::Error::custom("framerate must be finite and positive"))
		}
	}
}

impl<'de> serde_with::DeserializeAs<'de, f64> for Framerate {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
		let value = f64::deserialize(deserializer)?;
		if value.is_finite() && value > 0.0 {
			Ok(value)
		} else {
			Err(serde::de::Error::custom("framerate must be finite and positive"))
		}
	}
}

impl<'de> serde_with::DeserializeAs<'de, u16> for Pid {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<u16, D::Error> {
		check_pid(u16::deserialize(deserializer)?).map_err(serde::de::Error::custom)
	}
}

/// Read milliseconds, any number from 0 to [`MAX_SAFE_INTEGER`], with `round` taking the fraction of
/// one to whole nanoseconds.
fn read_millis<'de, D: serde::Deserializer<'de>>(deserializer: D, round: fn(f64) -> f64) -> Result<Duration, D::Error> {
	let millis = f64::deserialize(deserializer)?;
	// `MAX_SAFE_INTEGER` converts to f64 exactly.
	if !(0.0..=MAX_SAFE_INTEGER as f64).contains(&millis) {
		return Err(serde::de::Error::custom(format!(
			"duration {millis} is outside 0 to 2^53 - 1 milliseconds"
		)));
	}
	let whole = millis.trunc();
	let nanos = round((millis - whole) * 1_000_000.0) as u64;
	Ok(Duration::from_millis(whole as u64) + Duration::from_nanos(nanos))
}

/// A [`serde_with`] adapter for `jitter` and `delay`: milliseconds, read and written as any number
/// from 0 to [`MAX_SAFE_INTEGER`].
struct Millis;

impl serde_with::SerializeAs<Duration> for Millis {
	fn serialize_as<S: serde::Serializer>(source: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
		let millis = source.as_millis() as f64 + f64::from(source.subsec_nanos() % 1_000_000) / 1_000_000.0;
		if millis > MAX_SAFE_INTEGER as f64 {
			return Err(serde::ser::Error::custom("duration exceeds 2^53 - 1 milliseconds"));
		}
		serializer.serialize_f64(millis)
	}
}

impl<'de> serde_with::DeserializeAs<'de, Duration> for Millis {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
		read_millis(deserializer, f64::round)
	}
}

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
		// Round a fraction up to the nanosecond, so the maximum is never understated.
		read_millis(deserializer, f64::ceil)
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

		check_renditions(&self.tracks).map_err(serde::ser::Error::custom)?;
		check_init_bytes(self.tracks.iter().map(|track| track.init_data.as_deref()))
			.map_err(serde::ser::Error::custom)?;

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
		check_renditions(&wire.tracks).map_err(serde::de::Error::custom)?;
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
		check_init_bytes(wire.tracks.iter().map(|track| {
			track.init_data.as_deref().or_else(|| {
				let entry = by_id.get(track.init_ref.as_deref()?)?;
				Some(&*entry.data)
			})
		}))
		.map_err(serde::de::Error::custom)?;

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

fn check_renditions(tracks: &[Track]) -> Result<(), String> {
	let count = tracks
		.iter()
		.filter(|track| track.role.is_some() && track.packaging != Packaging::Mpeg2ts)
		.count();
	if count > MAX_RENDITIONS {
		return Err(format!("MSF catalog lists more than {MAX_RENDITIONS} renditions"));
	}
	Ok(())
}

/// Refuse tracks whose init data, given per track, sums past [`MAX_INIT_BYTES`].
fn check_init_bytes<'a>(tracks: impl Iterator<Item = Option<&'a str>>) -> Result<(), String> {
	let mut remaining = MAX_INIT_BYTES;
	for data in tracks.flatten() {
		remaining = remaining
			.checked_sub(data.len())
			.ok_or_else(|| format!("MSF catalog exceeds {MAX_INIT_BYTES} resolved initData bytes"))?;
	}
	Ok(())
}

fn is_false(value: &bool) -> bool {
	!*value
}

/// The on-wire catalog shape, carrying the bits [`Catalog`] hides from callers.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound(serialize = "E: Serialize", deserialize = "E: serde::de::DeserializeOwned"))]
struct Wire<E> {
	version: WireVersion,
	#[serde_as(as = "NotNull<Safe>")]
	#[serde(default)]
	generated_at: Option<u64>,
	#[serde(default, skip_serializing_if = "is_false")]
	is_complete: bool,
	#[serde(default)]
	tracks: Vec<Track>,
	#[serde_as(as = "NotNull")]
	#[serde(default)]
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
mod test;
