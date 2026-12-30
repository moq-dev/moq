use std::collections::{BTreeMap, btree_map};

use serde::{Deserialize, Serialize};

use crate::catalog::Mode;
use crate::catalog::millis::MillisCeil;

/// The binary tracks a broadcast publishes, keyed by track name.
///
/// Each frame is an opaque blob: a serialized state snapshot or a sequence of samples in
/// some application format. Each entry says how to read the track (its [`mode`](BinaryConfig::mode))
/// without a consumer having to know the application.
/// Use [`Json`](crate::catalog::Json) instead when the payloads are JSON, so a generic consumer can
/// read them.
///
/// Marked `#[non_exhaustive]` so additional optional fields can be added without bumping the major
/// version. External callers start from [`Binary::default`] and fill in what they need
/// ([`insert`](Self::insert)); struct-literal construction is not available outside this crate.
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct Binary {
	/// A map of track name to configuration.
	///
	/// A map rather than an array so it works with JSON Merge Patch, and a `BTreeMap` so keys are
	/// sorted for *some* deterministic behavior.
	#[serde(
		deserialize_with = "crate::catalog::deserialize_entries",
		serialize_with = "crate::catalog::serialize_entries"
	)]
	pub tracks: BTreeMap<String, BinaryConfig>,
}

impl crate::catalog::Entry for BinaryConfig {
	fn max_version() -> u64 {
		crate::catalog::ENTRY_VERSION
	}

	fn version(&self, id: &str) -> Option<u64> {
		match self.start.is_some() || self.end.is_some() {
			true => Some(crate::catalog::ENTRY_VERSION),
			false => crate::catalog::renamed_version(self, id),
		}
	}

	fn check(&self) -> crate::Result<()> {
		crate::catalog::check_rendition_window(self.start, self.end, self.timescale)
	}

	fn claims_version(&self) -> bool {
		self.extra.contains_key("version")
	}
}

impl Binary {
	/// Insert a track config, returning an error if the name already exists.
	pub fn insert(&mut self, name: &str, config: BinaryConfig) -> crate::Result<()> {
		let btree_map::Entry::Vacant(entry) = self.tracks.entry(name.to_string()) else {
			return Err(crate::Error::Duplicate(name.to_string()));
		};
		entry.insert(config);
		Ok(())
	}

	/// Remove the track from the catalog and return its configuration if found.
	pub fn remove(&mut self, name: &str) -> Option<BinaryConfig> {
		self.tracks.remove(name)
	}

	/// Whether there are no binary tracks, in which case the section is left off the wire.
	pub fn is_empty(&self) -> bool {
		self.tracks.is_empty()
	}
}

/// How to read one binary track.
///
/// Each frame is an opaque payload; [`mode`](Self::mode) says how the track's groups compose those
/// frames into what a consumer sees.
///
/// Marked `#[non_exhaustive]` so additional optional fields can be added without bumping the major
/// version. External callers build one with [`BinaryConfig::new`] and assign the optional fields
/// they need; struct-literal construction is not available outside this crate.
#[serde_with::serde_as]
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct BinaryConfig {
	/// Optional reference to another broadcast that publishes this track, expressed relative to the
	/// broadcast that served this catalog (e.g. `./source`). If unset, the track lives in the same
	/// broadcast as the catalog.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub broadcast: Option<moq_net::path::Relative>,

	/// The track's name in its broadcast, when it differs from this entry's ID: its key in the
	/// catalog. Absent means the ID is the track name, as in every catalog before this field.
	///
	/// Set it only when the ID can't be the name, such as two renditions of same-named tracks
	/// from different broadcasts. Readers resolve the name with
	/// [`Reference::track`](crate::catalog::Reference::track); one that predates the
	/// field subscribes to the ID instead.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub track: Option<String>,

	/// Whether the track is a latest-value blob or an append log. Always stated: see [`Mode`].
	#[serde_as(as = "serde_with::DisplayFromStr")]
	pub mode: Mode,

	/// An optional media type for each payload (e.g. `application/cbor`). Purely descriptive: a consumer
	/// that doesn't recognize it can still read the track.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull")]
	pub mime: Option<String>,

	/// Inclusive presentation start of the track's payloads, in [`timescale`](Self::timescale) units.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<crate::snapshot::Number>")]
	pub start: Option<u64>,

	/// Exclusive presentation end of the track's payloads, in [`timescale`](Self::timescale) units:
	/// what the application declared when it finished the track, since a payload has no duration.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<crate::snapshot::Number>")]
	pub end: Option<u64>,

	/// Units per second for the track's presentation window. Defaults to milliseconds.
	#[serde(
		default = "crate::catalog::rendition_timescale",
		skip_serializing_if = "crate::catalog::rendition_timescale_skip",
		deserialize_with = "crate::catalog::deserialize_timescale_or_default"
	)]
	pub timescale: u32,

	/// The maximum bitrate of the track in bits per second, if known, at most 2^53 - 1.
	#[serde(default)]
	#[serde_as(as = "crate::catalog::NotNull<crate::snapshot::Number>")]
	pub bitrate: Option<u64>,

	/// The largest media span the publisher hands to the transport behind a payload's timestamp,
	/// with the same meaning and whole-millisecond encoding as
	/// [`VideoConfig::jitter`](crate::catalog::VideoConfig::jitter).
	#[serde_as(as = "MillisCeil")]
	#[serde(default, skip_serializing_if = "crate::catalog::millis::absent")]
	pub jitter: Option<std::time::Duration>,

	/// How far this track's payloads persistently trail what the broadcast's other tracks already
	/// wrote, with the same meaning and encoding as
	/// [`VideoConfig::delay`](crate::catalog::VideoConfig::delay). Only measured for payloads that
	/// carry a capture time.
	#[serde_as(as = "MillisCeil")]
	#[serde(default, skip_serializing_if = "crate::catalog::millis::absent")]
	pub delay: Option<std::time::Duration>,

	/// Fields this build doesn't recognize, kept so the entry round-trips. Never `version`, which
	/// is computed when the entry is written.
	///
	/// A future [`Mode`] almost certainly comes with fields describing it, and
	/// preserving the discriminant without them would leave a relay republishing an entry nothing
	/// can act on. Same reason [`Container`](crate::catalog::Container) keeps an unknown container
	/// verbatim.
	#[serde(flatten)]
	pub extra: serde_json::Map<String, serde_json::Value>,
}

impl BinaryConfig {
	/// A config for a track read in `mode`, with no optional fields set.
	pub fn new(mode: Mode) -> Self {
		Self {
			broadcast: None,
			track: None,
			mode,
			mime: None,
			start: None,
			end: None,
			timescale: crate::catalog::rendition_timescale(),
			bitrate: None,
			jitter: None,
			delay: None,
			extra: Default::default(),
		}
	}
}

/// The config itself, so a data producer takes it wherever it takes an entry embedding one.
impl AsMut<BinaryConfig> for BinaryConfig {
	fn as_mut(&mut self) -> &mut Self {
		self
	}
}
