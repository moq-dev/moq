//! Composed broadcasts: the opt-in `compose.json` track (draft-lcurley-moq-compose).
//!
//! A composition places pictures and mixes sound from independent broadcasts on the composition
//! broadcast's clock. It is a timed snapshot track: each frame's timestamp is when that state takes
//! effect. Readers opt in, by caller choice or the [`SUFFIX`] on the broadcast name; a plain broadcast
//! is never probed for one. The broadcast's own `catalog.json`, if any, is a fallback for players
//! that do not composite, read by a compositing one only as the catalog of a source naming the
//! composition broadcast itself.
//!
//! Every time is an integer count of microseconds on the wire. [`Compose`] decodes from and encodes
//! to that shape, refusing anything the draft calls malformed, and [`select_layout`] picks the
//! layout fitting a viewport.

mod consumer;
mod producer;
mod select;
#[cfg(test)]
mod tests;

pub use consumer::Consumer;
pub use producer::Producer;
pub use select::select_layout;

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_with::{DeserializeAs, SerializeAs};

use crate::catalog::{MAX_SAFE_INTEGER, NotNull};

/// The composition track's name.
pub const TRACK: &str = "compose.json";

/// The final path segment suffix opting a broadcast into composition.
pub const SUFFIX: &str = ".compose";

/// The `compose.json` version this crate reads and writes.
pub const VERSION: u64 = 1;

/// Whether a broadcast's name opts it into composition: its final segment ends in [`SUFFIX`].
pub fn is_compose(path: &moq_net::Path) -> bool {
	path.as_str().ends_with(SUFFIX)
}

/// One state of a composition: its sources and the layouts placing them.
///
/// Marked `#[non_exhaustive]`: start from [`Compose::new`] and fill in the fields.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Compose {
	/// The composition time that keyframe `at` times count from, written in microseconds.
	///
	/// A mid-animation update (such as a source's drift correction) keeps the same `start`, so it
	/// does not restart animations.
	pub start: moq_net::Timestamp,

	/// The broadcasts the composition draws from, keyed by source ID.
	///
	/// Listing one subscribes to nothing. Each keeps its own catalog and timeline.
	pub sources: BTreeMap<String, Source>,

	/// The alternative layouts, in preference order; empty for an audio-only mix.
	///
	/// A viewer draws the one [`select_layout`] picks for its viewport.
	pub layouts: Vec<Layout>,
}

/// A broadcast the composition draws from.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Source {
	/// The source broadcast, relative to the composition broadcast; empty names the composition itself.
	///
	/// Resolve it with [`Path::try_resolve`](moq_net::Path::try_resolve): one walking above the
	/// root is refused by the [`Consumer`].
	pub broadcast: moq_net::path::Relative,

	/// Signed microseconds added to the source's timestamps to place them on the composition clock.
	#[serde(default, skip_serializing_if = "is_default")]
	pub offset: i64,

	/// Adjusts the source's normal track subscription priorities, saturating at the `i8` limits.
	#[serde(default, skip_serializing_if = "is_default")]
	pub priority: i8,

	/// Whether a viewer may turn the source off, releasing its subscriptions.
	#[serde(default, skip_serializing_if = "is_default")]
	pub toggle: bool,

	/// How the source's audio is mixed; absent plays none of it.
	#[serde_as(as = "NotNull<Object>")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sound: Option<Sound>,
}

impl Source {
	/// A silent source at `broadcast` with every default.
	pub fn new(broadcast: impl Into<moq_net::path::Relative>) -> Self {
		Self {
			broadcast: broadcast.into(),
			offset: 0,
			priority: 0,
			toggle: false,
			sound: None,
		}
	}
}

/// How a source's audio is mixed.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Sound {
	/// Linear gain, at least zero.
	pub gain: f64,

	/// Whether the source is muted, keeping its gain for when it is not.
	#[serde(default, skip_serializing_if = "is_default")]
	pub muted: bool,

	/// Stereo position from `-1` (left) to `1` (right).
	#[serde(default, skip_serializing_if = "is_default")]
	pub pan: f64,

	/// How long the source's audio is delayed in the mix, written in microseconds.
	#[serde_as(as = "Micros")]
	#[serde(default, skip_serializing_if = "Duration::is_zero")]
	pub delay: Duration,
}

impl Sound {
	/// Unmuted, centered, undelayed sound at `gain`.
	pub fn new(gain: f64) -> Self {
		Self {
			gain,
			muted: false,
			pan: 0.0,
			delay: Duration::ZERO,
		}
	}
}

/// A width and height in pixels: a layout's canvas, or a viewer's viewport.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct Size {
	/// Width in pixels.
	pub width: NonZeroU32,
	/// Height in pixels.
	pub height: NonZeroU32,
}

impl Size {
	/// A size of `width` by `height`.
	pub fn new(width: NonZeroU32, height: NonZeroU32) -> Self {
		Self { width, height }
	}
}

/// A canvas and the pictures drawn on it.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Layout {
	/// The canvas the pictures are placed on, letterboxed or pillarboxed into the viewport.
	#[serde_as(as = "Object")]
	pub canvas: Size,

	/// The pictures, back to front.
	#[serde_as(as = "Vec<Object>")]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub pictures: Vec<Picture>,
}

impl Layout {
	/// An empty layout on `canvas`.
	pub fn new(canvas: Size) -> Self {
		Self {
			canvas,
			pictures: Vec::new(),
		}
	}
}

/// A source's video placed on a layout's canvas.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Picture {
	/// The [`Compose::sources`] key drawn.
	pub source: String,

	/// Where the picture is drawn, in canvas pixels.
	#[serde_as(as = "Object")]
	pub rect: Rect,

	/// Whether the picture is drawn; a hidden one needs no video.
	#[serde(default = "default_true", skip_serializing_if = "is_true")]
	pub visible: bool,

	/// The fraction of each edge of the source's picture cut away.
	#[serde_as(as = "Object")]
	#[serde(default, skip_serializing_if = "Crop::is_none")]
	pub crop: Crop,

	/// Opacity from `0` (transparent) to `1` (opaque).
	#[serde(default = "default_one", skip_serializing_if = "is_one")]
	pub opacity: f64,

	/// Animation poses in nondecreasing `at` order.
	#[serde_as(as = "Vec<Object>")]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub keyframes: Vec<Keyframe>,
}

impl Picture {
	/// A visible, uncropped, opaque picture of `source` at `rect`.
	pub fn new(source: impl Into<String>, rect: Rect) -> Self {
		Self {
			source: source.into(),
			rect,
			visible: true,
			crop: Crop::default(),
			opacity: 1.0,
			keyframes: Vec::new(),
		}
	}
}

/// A rectangle in canvas pixels.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct Rect {
	/// Left edge.
	pub x: i32,
	/// Top edge.
	pub y: i32,
	/// Width.
	pub width: NonZeroU32,
	/// Height.
	pub height: NonZeroU32,
}

impl Rect {
	/// The rectangle at `(x, y)` sized `width` by `height`.
	pub fn new(x: i32, y: i32, width: NonZeroU32, height: NonZeroU32) -> Self {
		Self { x, y, width, height }
	}
}

/// The fraction of each edge cut away, each in `0..=1`, with opposing edges summing below `1`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Crop {
	/// Fraction cut from the left.
	#[serde(default, skip_serializing_if = "is_default")]
	pub left: f64,
	/// Fraction cut from the right.
	#[serde(default, skip_serializing_if = "is_default")]
	pub right: f64,
	/// Fraction cut from the top.
	#[serde(default, skip_serializing_if = "is_default")]
	pub top: f64,
	/// Fraction cut from the bottom.
	#[serde(default, skip_serializing_if = "is_default")]
	pub bottom: f64,
}

impl Crop {
	/// A crop cutting `left`, `right`, `top`, and `bottom` fractions.
	pub fn new(left: f64, right: f64, top: f64, bottom: f64) -> Self {
		Self {
			left,
			right,
			top,
			bottom,
		}
	}

	/// Whether nothing is cut.
	pub fn is_none(&self) -> bool {
		*self == Self::default()
	}

	fn check(&self) -> Result<(), String> {
		let edges = [self.left, self.right, self.top, self.bottom];
		if !edges.iter().all(|edge| (0.0..=1.0).contains(edge)) {
			return Err("crop edges must be in 0..=1".into());
		}
		if self.left + self.right >= 1.0 || self.top + self.bottom >= 1.0 {
			return Err("opposing crop edges must sum below 1".into());
		}
		Ok(())
	}
}

/// A picture's pose at `at` after [`Compose::start`], relative to its own `rect`.
///
/// Before the first keyframe and after the last, the picture holds that keyframe's pose.
#[serde_with::serde_as]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Keyframe {
	/// The time after [`Compose::start`], written in microseconds.
	#[serde_as(as = "Micros")]
	pub at: Duration,

	/// The easing of the transition arriving at this pose.
	#[serde(default, skip_serializing_if = "is_default")]
	pub ease: Ease,

	/// Pixels added to the picture's `rect.x`.
	#[serde(default, skip_serializing_if = "is_default")]
	pub x: i32,
	/// Pixels added to the picture's `rect.y`.
	#[serde(default, skip_serializing_if = "is_default")]
	pub y: i32,
	/// Pixels added to the picture's `rect.width`; the sum stays positive.
	#[serde(default, skip_serializing_if = "is_default")]
	pub width: i32,
	/// Pixels added to the picture's `rect.height`; the sum stays positive.
	#[serde(default, skip_serializing_if = "is_default")]
	pub height: i32,

	/// The crop at this pose, replacing the picture's; absent keeps the picture's.
	#[serde_as(as = "NotNull<Object>")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub crop: Option<Crop>,

	/// Multiplies the picture's opacity, in `0..=1`.
	#[serde(default = "default_one", skip_serializing_if = "is_one")]
	pub opacity: f64,
}

impl Keyframe {
	/// The picture's own pose at `at`.
	pub fn new(at: Duration) -> Self {
		Self {
			at,
			ease: Ease::default(),
			x: 0,
			y: 0,
			width: 0,
			height: 0,
			crop: None,
			opacity: 1.0,
		}
	}
}

/// How a transition between keyframes progresses, as the CSS easing keyword of the same name.
#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum Ease {
	/// Constant speed.
	Linear,
	/// Starts slow: `cubic-bezier(0.42, 0, 1, 1)`.
	In,
	/// Ends slow: `cubic-bezier(0, 0, 0.58, 1)`.
	Out,
	/// Starts and ends slow: `cubic-bezier(0.42, 0, 0.58, 1)`.
	#[default]
	InOut,
}

// Only from a string: serde's derived form would also take `{"linear": null}`.
impl<'de> Deserialize<'de> for Ease {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		match String::deserialize(deserializer)?.as_str() {
			"linear" => Ok(Self::Linear),
			"in" => Ok(Self::In),
			"out" => Ok(Self::Out),
			"in_out" => Ok(Self::InOut),
			other => Err(serde::de::Error::unknown_variant(
				other,
				&["linear", "in", "out", "in_out"],
			)),
		}
	}
}

/// The wire shape of [`Compose`] as it decodes, with its `version`.
#[serde_with::serde_as]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
	// Checked before the rest decodes; named so `deny_unknown_fields` accepts it.
	#[serde(rename = "version")]
	_version: serde::de::IgnoredAny,
	#[serde_as(as = "Micros")]
	start: moq_net::Timestamp,
	#[serde_as(as = "BTreeMap<_, Object>")]
	#[serde(default)]
	sources: BTreeMap<String, Source>,
	#[serde(default, deserialize_with = "deserialize_layouts")]
	layouts: Vec<Layout>,
}

impl Compose {
	/// An empty composition with keyframes counted from `start`.
	pub fn new(start: moq_net::Timestamp) -> Self {
		Self {
			start,
			sources: BTreeMap::new(),
			layouts: Vec::new(),
		}
	}

	/// Track properties for creating the [`TRACK`] with
	/// [`create_track`](moq_net::broadcast::Producer::create_track).
	///
	/// Timed in microseconds, the unit of every composition time, fresh for the media's
	/// [`MAX_AGE`](crate::container::MAX_AGE) so a viewer playing behind the live edge still
	/// receives each update it holds until its timestamp, at catalog priority, and compressed.
	pub fn default_track_info() -> moq_net::track::Info {
		moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MICRO)
			.with_max_age(crate::container::MAX_AGE)
			.with_priority(crate::catalog::PRIORITY.catalog)
			.with_compression(moq_net::track::Compression::Deflate)
	}

	/// Decode one composition state.
	///
	/// Fails with [`Error::UnsupportedCompose`](crate::Error::UnsupportedCompose) for a `version`
	/// other than [`VERSION`], checked before anything else since another version may reshape the
	/// rest, and with [`Error::Json`](crate::Error::Json) for a malformed one.
	pub(crate) fn from_value(mut value: serde_json::Value) -> crate::Result<Self> {
		integral(&mut value);
		let version = value
			.get("version")
			.ok_or_else(|| crate::Error::Json("missing compose version".into()))?;
		let version: u64 = serde_json::from_value(version.clone())?;
		safe(version, "version").map_err(crate::Error::Json)?;
		if version != VERSION {
			return Err(crate::Error::UnsupportedCompose(version));
		}
		let Wire {
			start,
			sources,
			layouts,
			..
		} = crate::catalog::deserialize_object(value)?;
		let compose = Self {
			start,
			sources,
			layouts,
		};
		compose.check()?;
		Ok(compose)
	}

	/// Refuse a value out of range or a picture naming no source with [`Error::Json`](crate::Error::Json).
	///
	/// Decoding and encoding already run this, so it catches a composition built by hand early.
	pub fn check(&self) -> crate::Result<()> {
		self.check_inner()
			.map_err(|err| crate::Error::Json(format!("invalid compose: {err}")))
	}

	fn check_inner(&self) -> Result<(), String> {
		let start = self.start.as_micros().map_err(|_| "start must be a scaled timestamp")?;
		safe(u64::try_from(start).unwrap_or(u64::MAX), "start")?;
		for (id, source) in &self.sources {
			source.check().map_err(|err| format!("source {id}: {err}"))?;
		}
		for (index, layout) in self.layouts.iter().enumerate() {
			for picture in &layout.pictures {
				if !self.sources.contains_key(&picture.source) {
					return Err(format!("layout {index}: picture names no source: {}", picture.source));
				}
				picture.check().map_err(|err| format!("layout {index}: {err}"))?;
			}
		}
		Ok(())
	}
}

impl Source {
	fn check(&self) -> Result<(), String> {
		if self.offset.unsigned_abs() > MAX_SAFE_INTEGER {
			return Err("offset exceeds the JSON safe range".into());
		}
		if let Some(sound) = &self.sound {
			if !(sound.gain >= 0.0 && sound.gain.is_finite()) {
				return Err("gain must be finite and at least 0".into());
			}
			if !(-1.0..=1.0).contains(&sound.pan) {
				return Err("pan must be in -1..=1".into());
			}
			safe_micros(sound.delay, "delay")?;
		}
		Ok(())
	}
}

impl Picture {
	fn check(&self) -> Result<(), String> {
		self.crop.check()?;
		if !(0.0..=1.0).contains(&self.opacity) {
			return Err("opacity must be in 0..=1".into());
		}
		let mut at = Duration::ZERO;
		for keyframe in &self.keyframes {
			safe_micros(keyframe.at, "keyframe at")?;
			if keyframe.at < at {
				return Err("keyframes must be in nondecreasing at order".into());
			}
			at = keyframe.at;
			if let Some(crop) = &keyframe.crop {
				crop.check()?;
			}
			if !(0.0..=1.0).contains(&keyframe.opacity) {
				return Err("keyframe opacity must be in 0..=1".into());
			}
			let width = i64::from(self.rect.width.get()) + i64::from(keyframe.width);
			let height = i64::from(self.rect.height.get()) + i64::from(keyframe.height);
			if width <= 0 || height <= 0 {
				return Err("a keyframe's width and height must stay positive".into());
			}
		}
		Ok(())
	}
}

// Checked, so nothing writes a state a reader would refuse.
impl Serialize for Compose {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		use serde::ser::SerializeMap;
		self.check_inner()
			.map_err(|err| serde::ser::Error::custom(format!("invalid compose: {err}")))?;
		let mut map = serializer.serialize_map(None)?;
		map.serialize_entry("version", &VERSION)?;
		map.serialize_entry(
			"start",
			&serde_with::ser::SerializeAsWrap::<_, Micros>::new(&self.start),
		)?;
		if !self.sources.is_empty() {
			map.serialize_entry("sources", &self.sources)?;
		}
		if !self.layouts.is_empty() {
			map.serialize_entry("layouts", &self.layouts)?;
		}
		map.end()
	}
}

impl<'de> Deserialize<'de> for Compose {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		// Strict, so a repeated member is refused as moq-json refuses it, not collapsed to one copy.
		let value = crate::catalog::deserialize_strict(deserializer)?;
		Self::from_value(value).map_err(serde::de::Error::custom)
	}
}

pub(super) use crate::catalog::json_error;

fn safe_micros(value: Duration, name: &str) -> Result<(), String> {
	safe(u64::try_from(value.as_micros()).unwrap_or(u64::MAX), name)
}

fn safe(value: u64, name: &str) -> Result<(), String> {
	match value <= MAX_SAFE_INTEGER {
		true => Ok(()),
		false => Err(format!("{name} exceeds the JSON safe range")),
	}
}

/// Rewrite each integral float within the JSON safe range as the integer it spells, as JSON
/// readers without an integer type (JavaScript's) see it, so `1.0` reads like `1` everywhere.
fn integral(value: &mut serde_json::Value) {
	match value {
		serde_json::Value::Number(number) if number.is_f64() => {
			let float = number.as_f64().unwrap_or(f64::NAN);
			if float.fract() == 0.0 && float.abs() <= MAX_SAFE_INTEGER as f64 {
				*value = serde_json::Value::from(float as i64);
			}
		}
		serde_json::Value::Array(items) => items.iter_mut().for_each(integral),
		serde_json::Value::Object(members) => members.values_mut().for_each(integral),
		_ => {}
	}
}

/// A [`serde_with`] adapter writing a time as unsigned safe-integer microseconds.
struct Micros;

impl SerializeAs<Duration> for Micros {
	fn serialize_as<S: serde::Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
		let micros = u64::try_from(value.as_micros()).map_err(serde::ser::Error::custom)?;
		crate::snapshot::Number::serialize_as(&micros, serializer)
	}
}

impl<'de> DeserializeAs<'de, Duration> for Micros {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
		crate::snapshot::Number::deserialize_as(deserializer).map(Duration::from_micros)
	}
}

impl SerializeAs<moq_net::Timestamp> for Micros {
	fn serialize_as<S: serde::Serializer>(value: &moq_net::Timestamp, serializer: S) -> Result<S::Ok, S::Error> {
		let micros = value.as_micros().map_err(serde::ser::Error::custom)?;
		let micros = u64::try_from(micros).map_err(serde::ser::Error::custom)?;
		crate::snapshot::Number::serialize_as(&micros, serializer)
	}
}

impl<'de> DeserializeAs<'de, moq_net::Timestamp> for Micros {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<moq_net::Timestamp, D::Error> {
		moq_net::Timestamp::from_micros(crate::snapshot::Number::deserialize_as(deserializer)?)
			.map_err(serde::de::Error::custom)
	}
}

/// Present `layouts` must hold one: absence already means audio-only.
fn deserialize_layouts<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Layout>, D::Error> {
	let layouts = <Vec<Object> as DeserializeAs<'de, Vec<Layout>>>::deserialize_as(deserializer)?;
	if layouts.is_empty() {
		return Err(serde::de::Error::custom(
			"layouts must not be empty; omit it for audio-only",
		));
	}
	Ok(layouts)
}

/// A [`serde_with`] adapter decoding a struct only from a JSON object, never serde's array form.
struct Object;

impl<T: Serialize> SerializeAs<T> for Object {
	fn serialize_as<S: serde::Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
		value.serialize(serializer)
	}
}

impl<'de, T: DeserializeOwned> DeserializeAs<'de, T> for Object {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
		crate::catalog::deserialize_object(deserializer)
	}
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
	*value == T::default()
}

fn default_true() -> bool {
	true
}

fn is_true(value: &bool) -> bool {
	*value
}

fn default_one() -> f64 {
	1.0
}

fn is_one(value: &f64) -> bool {
	*value == 1.0
}
