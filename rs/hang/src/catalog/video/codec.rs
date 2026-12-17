use super::*;

use std::str::FromStr;

use derive_more::{Display, From};
use serde::{Deserialize, Serialize};

use crate::Error;

/// Supported video codec mimetypes, (de)serialized as the codec string.
#[derive(Debug, Clone, PartialEq, Eq, Display, From)]
#[non_exhaustive]
pub enum VideoCodec {
	/// H.264/AVC codec with profile and level information
	H264(H264),
	/// H.265/HEVC codec with profile and level information
	H265(H265),
	/// VP9 codec with profile and color information
	VP9(VP9),
	/// AV1 codec with profile and level information
	AV1(AV1),

	/// VP8 codec (no additional parameters)
	#[display("vp8")]
	VP8,

	/// Unknown or unsupported codec with original string
	#[display("{_0}")]
	Unknown(String),
}

/// Coarse video codec family, used for tag-only matching.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VideoCodecKind {
	/// H.264 / AVC.
	H264,
	/// H.265 / HEVC.
	H265,
	/// VP8.
	VP8,
	/// VP9.
	VP9,
	/// AV1.
	AV1,
	/// Any codec not listed above.
	Unknown,
}

impl VideoCodec {
	/// Return the coarse codec family for tag-only matching.
	pub fn kind(&self) -> VideoCodecKind {
		match self {
			Self::H264(_) => VideoCodecKind::H264,
			Self::H265(_) => VideoCodecKind::H265,
			Self::VP9(_) => VideoCodecKind::VP9,
			Self::AV1(_) => VideoCodecKind::AV1,
			Self::VP8 => VideoCodecKind::VP8,
			Self::Unknown(_) => VideoCodecKind::Unknown,
		}
	}
}

impl VideoCodecKind {
	/// What this codec needs against H.264 for the same picture ([`super::typical_bitrate`]). An
	/// unknown codec counts as H.264.
	pub fn bitrate_scale(self) -> f64 {
		match self {
			Self::H264 | Self::Unknown => 1.0,
			Self::H265 => 0.7,
			Self::VP8 => 1.1,
			Self::VP9 => 0.8,
			Self::AV1 => 0.6,
		}
	}
}

/// A codec's tier (H.265 general tier, AV1 `seq_tier`), which bounds its bitrate at a level.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Tier {
	/// The Main tier: `L` in an H.265 codec string, `M` in an AV1 one.
	#[default]
	Main,
	/// The High tier: `H` in both.
	High,
}

impl Serialize for VideoCodec {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.collect_str(self)
	}
}

impl<'de> Deserialize<'de> for VideoCodec {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let codec = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
		codec.parse().map_err(serde::de::Error::custom)
	}
}

impl FromStr for VideoCodec {
	type Err = Error;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		if s.starts_with("avc1.") || s.starts_with("avc3.") {
			return H264::from_str(s).map(Into::into);
		} else if s.starts_with("hvc1.") || s.starts_with("hev1.") {
			return H265::from_str(s).map(Into::into);
		} else if s == "vp8" {
			return Ok(Self::VP8);
		} else if s.starts_with("vp09.") {
			return VP9::from_str(s).map(Into::into);
		} else if s.starts_with("av01.") {
			return AV1::from_str(s).map(Into::into);
		}

		Ok(Self::Unknown(s.to_string()))
	}
}
