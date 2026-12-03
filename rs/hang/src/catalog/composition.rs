//! A timed picture and sound mix over a program broadcast.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use serde_with::SerializeAs;

use super::{MAX_SAFE_INTEGER, NotNull};
use crate::snapshot::Number;

// Serde also decodes structs from positional arrays. Composition members are JSON objects.
struct Object;

impl<'de, T: serde::de::DeserializeOwned> serde_with::DeserializeAs<'de, T> for Object {
	fn deserialize_as<D: serde::Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
		super::deserialize_object(deserializer)
	}
}

// JavaScript reads exponent and decimal notation as numbers too.
pub(super) fn safe_integer(number: &serde_json::Number) -> Option<i64> {
	let value = number.as_f64()?;
	(value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER as f64).then_some(value as i64)
}

fn integer<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
	use serde::de::IntoDeserializer;
	let number = serde_json::Number::deserialize(deserializer)?;
	let value = safe_integer(&number).ok_or_else(|| serde::de::Error::custom("expected a JSON safe integer"))?;
	T::deserialize(value.into_deserializer())
}

/// The supported composition format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct Version;

impl From<Version> for u64 {
	fn from(_: Version) -> Self {
		2
	}
}

impl TryFrom<u64> for Version {
	type Error = &'static str;
	fn try_from(version: u64) -> Result<Self, Self::Error> {
		(version == 2).then_some(Self).ok_or("unsupported composition version")
	}
}

/// A timed composition on the program's clock.
#[serde_with::serde_as]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Composition {
	/// The composition format version.
	#[serde(deserialize_with = "integer")]
	pub version: Version,
	/// The coordinate space in pixels.
	#[serde(deserialize_with = "super::deserialize_object")]
	pub canvas: Canvas,
	/// The scene's start on the program clock in microseconds.
	#[serde(serialize_with = "Number::serialize_as", deserialize_with = "integer")]
	pub start: u64,
	/// The main broadcast, with zero offset.
	#[serde(deserialize_with = "super::deserialize_object")]
	pub program: Program,
	/// Independently selectable broadcasts by source ID.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	#[serde_as(deserialize_as = "BTreeMap<_, Object>")]
	pub sources: BTreeMap<String, Child>,
	/// Pictures over the program in back-to-front order.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(deserialize_as = "Vec<Object>")]
	pub pictures: Vec<Picture>,
}

/// The program's canvas in pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Canvas {
	/// Canvas width.
	#[serde(deserialize_with = "integer")]
	pub width: NonZeroU32,
	/// Canvas height.
	#[serde(deserialize_with = "integer")]
	pub height: NonZeroU32,
}

/// A broadcast relative to the catalog, optionally pinned to a publisher identity.
#[serde_with::serde_as]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Program {
	/// Relative broadcast reference.
	pub broadcast: moq_net::path::Relative,
	/// Named identity whose timeline the composer observed.
	#[serde_as(as = "NotNull<serde_with::DisplayFromStr>")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub instance: Option<moq_net::Identity>,
}

/// An independently timed source broadcast.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Child {
	/// Where to find the source and which stream produced its timestamps.
	#[serde(flatten)]
	pub stream: Program,
	/// Microseconds added to a source PTS to obtain a program PTS.
	#[serde(default)]
	#[serde(deserialize_with = "integer")]
	pub offset: i64,
	/// Adjustment to each track's normal subscription priority.
	#[serde(default)]
	#[serde(deserialize_with = "integer")]
	pub priority: i8,
	/// Whether the viewer may disable this source.
	#[serde(default)]
	pub toggle: bool,
	/// The source's contribution to the mix.
	#[serde(
		default,
		skip_serializing_if = "Option::is_none",
		deserialize_with = "super::deserialize_some"
	)]
	pub sound: Option<Sound>,
}

/// A source's audio strip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Sound {
	/// Linear gain, with one at unity.
	pub gain: f64,
	/// Silence the source while retaining its gain.
	#[serde(default)]
	pub muted: bool,
	/// Pan from left (-1) to right (1).
	#[serde(default)]
	pub pan: f64,
	/// Additional audio delay in microseconds.
	#[serde(default)]
	#[serde(serialize_with = "Number::serialize_as", deserialize_with = "integer")]
	pub delay: u64,
}

/// A picture's rectangle in canvas pixels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rect {
	/// Left edge.
	pub x: f64,
	/// Top edge.
	pub y: f64,
	/// Width after stretching.
	pub width: f64,
	/// Height after stretching.
	pub height: f64,
}

/// Fractions removed from the four edges of the input picture.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Crop {
	/// Fraction removed from the left.
	pub left: f64,
	/// Fraction removed from the top.
	pub top: f64,
	/// Fraction removed from the right.
	pub right: f64,
	/// Fraction removed from the bottom.
	pub bottom: f64,
}

/// A reproducible picture filter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Filter {
	/// Multiply the picture's alpha by the given amount.
	Opacity {
		/// Opacity from zero to one.
		amount: f64,
	},
}

/// A picture placed over the main broadcast.
#[serde_with::serde_as]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Picture {
	/// Source ID from the composition's sources.
	pub source: String,
	/// Resting rectangle.
	#[serde(deserialize_with = "super::deserialize_object")]
	pub rect: Rect,
	/// Whether to draw this picture.
	#[serde(default = "super::enabled_default")]
	pub visible: bool,
	/// Crop before stretching.
	#[serde(default)]
	#[serde(deserialize_with = "super::deserialize_object")]
	pub crop: Crop,
	/// Filters applied in order.
	#[serde(default)]
	#[serde_as(deserialize_as = "Vec<Object>")]
	pub filters: Vec<Filter>,
	/// Poses in time order relative to the scene start.
	#[serde(default)]
	#[serde_as(deserialize_as = "Vec<Object>")]
	pub keyframes: Vec<Keyframe>,
}

/// A pose relative to the resting picture.
#[serde_with::serde_as]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Keyframe {
	/// Microseconds since the scene start.
	#[serde(serialize_with = "Number::serialize_as", deserialize_with = "integer")]
	pub at: u64,
	/// Interpolation from the previous pose.
	#[serde(default)]
	pub ease: Ease,
	/// Horizontal displacement in pixels.
	#[serde(default)]
	pub x: f64,
	/// Vertical displacement in pixels.
	#[serde(default)]
	pub y: f64,
	/// Width adjustment in pixels.
	#[serde(default)]
	pub width: f64,
	/// Height adjustment in pixels.
	#[serde(default)]
	pub height: f64,
	/// Further crop of the resting crop.
	#[serde(default)]
	#[serde(deserialize_with = "super::deserialize_object")]
	pub crop: Crop,
	/// Filters following the resting picture's filters.
	#[serde(default)]
	#[serde_as(deserialize_as = "Vec<Object>")]
	pub filters: Vec<Filter>,
}

/// The timing curve into a keyframe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ease {
	/// Constant speed.
	Linear,
	/// Cubic acceleration.
	In,
	/// Cubic deceleration.
	Out,
	/// Cubic acceleration and deceleration.
	#[default]
	InOut,
}

impl Composition {
	pub(super) fn check(&self) -> Result<(), &'static str> {
		for stream in std::iter::once(&self.program).chain(self.sources.values().map(|child| &child.stream)) {
			if stream.instance.as_ref().is_some_and(moq_net::Identity::is_minted) {
				return Err("a composition cannot pin a minted identity");
			}
		}
		for child in self.sources.values() {
			if child.offset.unsigned_abs() > MAX_SAFE_INTEGER {
				return Err("composition source offset exceeds the JSON safe range");
			}
			if let Some(sound) = &child.sound
				&& (!sound.gain.is_finite() || sound.gain < 0.0 || !(-1.0..=1.0).contains(&sound.pan))
			{
				return Err("invalid composition sound");
			}
		}
		for picture in &self.pictures {
			if !self.sources.contains_key(&picture.source) {
				return Err("composition picture names a missing source");
			}
			let rect = &picture.rect;
			if ![rect.x, rect.y, rect.width, rect.height]
				.into_iter()
				.all(f64::is_finite)
				|| rect.width <= 0.0
				|| rect.height <= 0.0
			{
				return Err("invalid composition rectangle");
			}
			if !picture.keyframes.is_sorted_by_key(|frame| frame.at) {
				return Err("composition keyframes out of order");
			}
			for frame in &picture.keyframes {
				if ![frame.x, frame.y, frame.width, frame.height]
					.into_iter()
					.all(f64::is_finite)
				{
					return Err("invalid composition keyframe");
				}
			}
			for (crop, filters) in std::iter::once((&picture.crop, &picture.filters))
				.chain(picture.keyframes.iter().map(|f| (&f.crop, &f.filters)))
			{
				if ![crop.left, crop.right, crop.top, crop.bottom]
					.into_iter()
					.all(|edge| (0.0..1.0).contains(&edge))
					|| crop.left + crop.right >= 1.0
					|| crop.top + crop.bottom >= 1.0
				{
					return Err("invalid composition crop");
				}
				if !filters
					.iter()
					.all(|Filter::Opacity { amount }| (0.0..=1.0).contains(amount))
				{
					return Err("invalid composition opacity");
				}
			}
		}
		Ok(())
	}
}
