//! Preset geographic identity for a MoQ relay.
//!
//! Operators set `[geocode]` in the relay TOML (or CLI/env). The resolved
//! identity is:
//!
//! - emitted on `/metrics` and attached to qlog TraceSeq descriptions
//! - published as a well-known MoQT broadcast/track so clients and peer relays
//!   can discover it via announce or SUBSCRIBE it by path
//!   (draft-altanai-moq-relay-geocode Option 2)
//!
//! Location may be WGS84 coordinates, an IATA metro code, or both.

use anyhow::Context;
use moq_net::{Path, Timestamp, origin, track};
use serde::{Deserialize, Serialize};

/// Broadcast path prefix for geocode advertisements.
///
/// No leading `.`, so the broadcast appears on MoQT announce streams and peers
/// can discover `geocode/node/*` without a prior side channel. The track name
/// [`IDENTITY_TRACK`] is the stable payload.
pub const PREFIX: &str = "geocode";

/// Track name carrying the identity JSON object (lat/lon and/or IATA).
pub const IDENTITY_TRACK: &str = "identity.json";

/// Geographic identity knobs loaded from `[geocode]`.
///
/// Inactive until either both coordinates are set, or [`Self::iata_code`] is set.
/// Optional labels (`relay_id`, `country`, …) decorate metrics, qlog, and the
/// MoQT identity track when present.
#[derive(usage_rs::Args, Clone, Debug, Default, Deserialize, Serialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
	/// Unique relay identifier for advertisements and metric labels.
	#[usage(long = "geocode-relay-id", env = "MOQ_GEOCODE_RELAY_ID", setting = "geocode.relay_id")]
	pub relay_id: Option<String>,

	/// WGS84 latitude in decimal degrees (−90…90).
	#[usage(long = "geocode-latitude", env = "MOQ_GEOCODE_LATITUDE", setting = "geocode.latitude")]
	pub latitude: Option<f64>,

	/// WGS84 longitude in decimal degrees (−180…180).
	#[usage(long = "geocode-longitude", env = "MOQ_GEOCODE_LONGITUDE", setting = "geocode.longitude")]
	pub longitude: Option<f64>,

	/// Optional altitude in meters above the WGS84 ellipsoid.
	#[usage(long = "geocode-altitude", env = "MOQ_GEOCODE_ALTITUDE", setting = "geocode.altitude")]
	pub altitude: Option<f64>,

	/// Optional 3-letter IATA airport / metro code (e.g. `JFK`).
	/// Sufficient on its own when coordinates are omitted.
	#[usage(long = "geocode-iata-code", env = "MOQ_GEOCODE_IATA_CODE", setting = "geocode.iata_code")]
	pub iata_code: Option<String>,

	/// Optional ISO 3166-1 alpha-2 country code (e.g. `US`).
	#[usage(long = "geocode-country", env = "MOQ_GEOCODE_COUNTRY", setting = "geocode.country")]
	pub country: Option<String>,

	/// Optional ISO 3166-2 subdivision (e.g. `US-NY`).
	#[usage(
		long = "geocode-subdivision",
		env = "MOQ_GEOCODE_SUBDIVISION",
		setting = "geocode.subdivision"
	)]
	pub subdivision: Option<String>,
}

/// Resolved geocode identity ready for metrics / qlog / MoQT advertisement.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
	/// Relay identifier, possibly defaulted from stats/cluster node.
	pub relay_id: String,
	/// WGS84 latitude, when configured.
	pub latitude: Option<f64>,
	/// WGS84 longitude, when configured.
	pub longitude: Option<f64>,
	/// Optional altitude in meters.
	pub altitude: Option<f64>,
	/// Optional IATA code.
	pub iata_code: Option<String>,
	/// Optional country code.
	pub country: Option<String>,
	/// Optional subdivision code.
	pub subdivision: Option<String>,
}

/// Keeps the geocode MoQT broadcast live for the relay process lifetime.
///
/// Dropping this withdraws `geocode/node/<relay_id>` from the origin.
pub struct Advertisement {
	/// Broadcast path, for logging and tests.
	pub path: Path,
	_route: origin::Route,
	_track: track::Producer,
}

impl Config {
	/// Validate ranges / formats and return the resolved identity, if configured.
	///
	/// Returns `Ok(None)` when no location is set. Requires either both
	/// latitude and longitude, or a non-empty IATA code (or both).
	pub(crate) fn resolve(&self, default_relay_id: Option<&str>) -> anyhow::Result<Option<Identity>> {
		let iata_code = match self.iata_code.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
			Some(code) => {
				anyhow::ensure!(
					code.len() == 3 && code.chars().all(|c| c.is_ascii_uppercase()),
					"geocode.iata_code must be a 3-letter uppercase IATA code (got {code:?})"
				);
				Some(code.to_owned())
			}
			None => None,
		};

		let coordinates = match (self.latitude, self.longitude) {
			(None, None) => None,
			(None, Some(_)) | (Some(_), None) => {
				anyhow::bail!("[geocode] requires both geocode.latitude and geocode.longitude");
			}
			(Some(latitude), Some(longitude)) => {
				anyhow::ensure!(
					(-90.0..=90.0).contains(&latitude),
					"geocode.latitude must be between -90 and 90 (got {latitude})"
				);
				anyhow::ensure!(
					(-180.0..=180.0).contains(&longitude),
					"geocode.longitude must be between -180 and 180 (got {longitude})"
				);
				Some((latitude, longitude))
			}
		};

		if coordinates.is_none() && iata_code.is_none() {
			anyhow::ensure!(
				self.relay_id.is_none()
					&& self.altitude.is_none()
					&& self.country.is_none()
					&& self.subdivision.is_none(),
				"[geocode] requires latitude+longitude and/or iata_code when any geocode field is set"
			);
			return Ok(None);
		}

		let country = match self.country.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
			Some(code) => {
				anyhow::ensure!(
					code.len() == 2 && code.chars().all(|c| c.is_ascii_uppercase()),
					"geocode.country must be an ISO 3166-1 alpha-2 code (got {code:?})"
				);
				Some(code.to_owned())
			}
			None => None,
		};

		let subdivision = self
			.subdivision
			.as_deref()
			.map(str::trim)
			.filter(|s| !s.is_empty())
			.map(str::to_owned);

		let relay_id = self
			.relay_id
			.as_deref()
			.map(str::trim)
			.filter(|s| !s.is_empty())
			.or(default_relay_id.map(str::trim).filter(|s| !s.is_empty()))
			.unwrap_or("relay")
			.to_owned();

		let (latitude, longitude) = match coordinates {
			Some((lat, lon)) => (Some(lat), Some(lon)),
			None => (None, None),
		};

		Ok(Some(Identity {
			relay_id,
			latitude,
			longitude,
			altitude: self.altitude,
			iata_code,
			country,
			subdivision,
		}))
	}
}

impl Identity {
	/// Broadcast path for this identity: `geocode/node/<relay_id>`.
	pub fn broadcast_path(&self) -> anyhow::Result<Path> {
		broadcast_path(&self.relay_id)
	}

	/// Compact JSON text for the MoQT identity track / qlog / log lines.
	///
	/// `relay_id` is always a JSON **string**. The text is UTF-8 (Rust `String`);
	/// use [`Self::to_json_utf8`] for the on-wire object bytes.
	///
	/// UTF-8 is required (not UTF-7): UTF-7 is obsolete for interchange, can hide
	/// ASCII delimiters via `+…-` shifts (XSS / JSON-hijacking when charset is
	/// guessed), has non-unique encodings, and is slower/larger for non-ASCII.
	/// RFC 8259 JSON and the draft SETUP options both assume UTF-8.
	pub fn to_json(&self) -> String {
		serde_json::Value::Object(self.json_object()).to_string()
	}

	/// UTF-8 bytes of [`Self::to_json`], for MoQT object payloads.
	pub fn to_json_utf8(&self) -> bytes::Bytes {
		bytes::Bytes::from(self.to_json().into_bytes())
	}

	fn json_object(&self) -> serde_json::Map<String, serde_json::Value> {
		let mut map = serde_json::Map::new();
		// Explicit JSON string: never a number, even if the id looks numeric.
		map.insert(
			"relay_id".into(),
			serde_json::Value::String(self.relay_id.clone()),
		);
		if let Some(latitude) = self.latitude {
			map.insert("latitude".into(), serde_json::json!(latitude));
		}
		if let Some(longitude) = self.longitude {
			map.insert("longitude".into(), serde_json::json!(longitude));
		}
		if let Some(altitude) = self.altitude {
			map.insert("altitude".into(), serde_json::json!(altitude));
		}
		if let Some(code) = &self.iata_code {
			map.insert("iata_code".into(), serde_json::Value::String(code.clone()));
		}
		if let Some(country) = &self.country {
			map.insert("country".into(), serde_json::Value::String(country.clone()));
		}
		if let Some(subdivision) = &self.subdivision {
			map.insert("subdivision".into(), serde_json::Value::String(subdivision.clone()));
		}
		map
	}

	/// qlog TraceSeq description string.
	pub fn qlog_description(&self) -> String {
		format!("moq-relay geocode {}", self.to_json())
	}
}

/// Build `geocode/node/<relay_id>`.
pub fn broadcast_path(relay_id: &str) -> anyhow::Result<Path> {
	let node = Path::new(relay_id).context("invalid geocode relay_id")?;
	Path::from_static(PREFIX)
		.join(&Path::from_static("node"))
		.and_then(|path| path.join(&node))
		.context("geocode broadcast path")
}

/// Announce `geocode/node/<relay_id>` with track [`IDENTITY_TRACK`] on `origin`.
///
/// Clients and peer relays discover the broadcast via MoQT announce (prefix
/// `geocode`) or SUBSCRIBE the known path to learn WGS84 and/or IATA identity.
/// Hold the returned [`Advertisement`] for as long as the ad should stay live.
pub fn advertise(origin: &origin::Producer, identity: &Identity) -> anyhow::Result<Advertisement> {
	let path = identity.broadcast_path()?;
	let route = origin
		.route(path.clone(), origin::RouteOptions::default())
		.with_context(|| format!("failed to announce geocode broadcast {path}"))?;

	let info = track::Info::default().with_compression(track::Compression::Deflate);
	let mut track = route
		.broadcast()
		.create_track(IDENTITY_TRACK, info)
		.context("geocode identity track already exists")?;

	let payload = identity.to_json_utf8();
	track
		.write_frame(Timestamp::unscaled(0), payload)
		.context("failed to write geocode identity UTF-8 JSON frame")?;

	tracing::info!(
		%path,
		track = IDENTITY_TRACK,
		relay_id = %identity.relay_id,
		latitude = ?identity.latitude,
		longitude = ?identity.longitude,
		iata_code = ?identity.iata_code,
		"geocode MoQT advertisement published"
	);

	Ok(Advertisement {
		path,
		_route: route,
		_track: track,
	})
}

/// Load and validate geocode from the top-level relay config pieces.
pub(crate) fn resolve_for_relay(
	geocode: &Config,
	stats_node: Option<&str>,
	cluster_node: Option<&str>,
) -> anyhow::Result<Option<Identity>> {
	let default_id = stats_node.or(cluster_node);
	geocode.resolve(default_id).context("invalid [geocode]")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn inactive_when_empty() {
		assert!(Config::default().resolve(None).unwrap().is_none());
	}

	#[test]
	fn requires_both_coordinates_when_one_set() {
		let cfg = Config {
			latitude: Some(40.0),
			..Config::default()
		};
		assert!(cfg.resolve(None).is_err());
	}

	#[test]
	fn resolves_coordinates_and_iata() {
		let cfg = Config {
			latitude: Some(40.6413),
			longitude: Some(-73.7781),
			iata_code: Some("JFK".into()),
			country: Some("US".into()),
			..Config::default()
		};
		let id = cfg.resolve(Some("local/host")).unwrap().unwrap();
		assert_eq!(id.relay_id, "local/host");
		assert_eq!(id.iata_code.as_deref(), Some("JFK"));
		assert_eq!(id.latitude, Some(40.6413));
		assert!(id.to_json().contains("40.6413"));
		assert_eq!(id.broadcast_path().unwrap().as_str(), "geocode/node/local/host");
	}

	#[test]
	fn resolves_iata_only() {
		let cfg = Config {
			iata_code: Some("LHR".into()),
			..Config::default()
		};
		let id = cfg.resolve(Some("lon/1")).unwrap().unwrap();
		assert_eq!(id.iata_code.as_deref(), Some("LHR"));
		assert!(id.latitude.is_none());
		assert!(id.to_json().contains("LHR"));
		assert!(!id.to_json().contains("latitude"));
	}

	#[test]
	fn advertise_publishes_identity_track() {
		let (origin, _driver) = origin::Producer::new(Default::default());
		let id = Identity {
			relay_id: "local/host".into(),
			latitude: Some(40.6413),
			longitude: Some(-73.7781),
			altitude: None,
			iata_code: Some("JFK".into()),
			country: Some("US".into()),
			subdivision: None,
		};
		let ad = advertise(&origin, &id).unwrap();
		assert_eq!(ad.path.as_str(), "geocode/node/local/host");
		// Holding `ad` keeps the route live; dropping it withdraws the broadcast.
		drop(ad);
	}

	#[test]
	fn identity_json_is_utf8_with_relay_id_string() {
		let id = Identity {
			relay_id: "42".into(), // must stay a JSON string, not a number
			latitude: Some(40.6413),
			longitude: Some(-73.7781),
			altitude: None,
			iata_code: Some("JFK".into()),
			country: Some("US".into()),
			subdivision: Some("US-NY".into()),
		};
		let bytes = id.to_json_utf8();
		let text = std::str::from_utf8(&bytes).expect("payload must be UTF-8");
		let value: serde_json::Value = serde_json::from_str(text).unwrap();
		assert_eq!(value["relay_id"], serde_json::json!("42"));
		assert!(value["relay_id"].is_string());
		assert!(!value["relay_id"].is_number());
		assert!(text.contains("\"relay_id\":\"42\""));
	}
}
