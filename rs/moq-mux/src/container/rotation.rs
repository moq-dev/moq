//! The display rotation a container declares, against the catalog's `video.rotation`.
//!
//! The catalog turns clockwise, and so does a `tkhd` matrix, whose y axis points down. A Matroska
//! `ProjectionPoseRoll` turns counterclockwise.

#[cfg(test)]
mod test;

use hang::catalog::{Video, VideoProperties};

/// A clockwise turn by a multiple of 90 degrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rotation {
	/// Upright as coded.
	None,
	/// 90 degrees clockwise.
	Quarter,
	/// 180 degrees.
	Half,
	/// 270 degrees clockwise.
	ThreeQuarter,
}

impl Rotation {
	/// The quarter turn nearest to `degrees` clockwise, as the catalog normalizes a rotation, or
	/// `None` when it is not finite.
	fn from_degrees(degrees: f64) -> Option<Self> {
		let mut properties = VideoProperties::default();
		properties.rotation = Some(degrees);
		let mut video = Video::default();
		video.set_properties(properties).ok()?;
		Some(match video.rotation? {
			90.0 => Self::Quarter,
			180.0 => Self::Half,
			270.0 => Self::ThreeQuarter,
			_ => Self::None,
		})
	}

	/// Clockwise degrees.
	fn degrees(self) -> f64 {
		match self {
			Self::None => 0.0,
			Self::Quarter => 90.0,
			Self::Half => 180.0,
			Self::ThreeQuarter => 270.0,
		}
	}

	/// The rotation `video` declares, or `None` when it declares no usable one.
	pub fn from_catalog(video: &Video) -> Option<Self> {
		video.rotation.and_then(Self::from_degrees)
	}

	#[cfg(feature = "mp4")]
	/// The rotation nearest to a `tkhd` matrix, whatever its scale, shear, or offsets, and whether
	/// it also mirrors the picture.
	///
	/// A mirroring matrix is read as a turn and then a horizontal flip, the order the catalog
	/// applies its own `rotation` and `flip`, so the turn alone still shows the picture upright. A
	/// matrix that collapses the picture without a direction, such as all zeros, turns nothing.
	pub fn from_matrix(matrix: &mp4_atom::Matrix) -> (Self, bool) {
		// A point (x, y) lands on (ax + cy, bx + dy).
		let [a, b, c, d] = [matrix.a, matrix.b, matrix.c, matrix.d].map(f64::from);
		let mirrored = a * d - b * c < 0.0;
		// Undoing the flip negates the x a point lands on.
		let (a, c) = if mirrored { (-a, -c) } else { (a, c) };
		let degrees = (b - c).atan2(a + d).to_degrees();
		(Self::from_degrees(degrees).unwrap_or(Self::None), mirrored)
	}

	#[cfg(feature = "mp4")]
	/// Turn the track `tkhd` describes, unless its matrix already does.
	pub fn write_matrix(self, tkhd: &mut mp4_atom::Tkhd) {
		if Self::from_matrix(&tkhd.matrix).0 == self {
			return;
		}
		const ONE: i32 = 1 << 16;
		// The turned picture is moved back to the origin, where players that apply the offsets
		// look for it. One too large to move that far is turned in place.
		let size = |size: mp4_atom::FixedPoint<u16>| {
			i32::try_from(u32::from(size.integer()) << 16 | u32::from(size.decimal())).unwrap_or(0)
		};
		let (width, height) = (size(tkhd.width), size(tkhd.height));
		let (a, b, c, d, x, y) = match self {
			Self::None => (ONE, 0, 0, ONE, 0, 0),
			Self::Quarter => (0, ONE, -ONE, 0, height, 0),
			Self::Half => (-ONE, 0, 0, -ONE, width, height),
			Self::ThreeQuarter => (0, -ONE, ONE, 0, 0, width),
		};
		tkhd.matrix = mp4_atom::Matrix {
			a,
			b,
			c,
			d,
			x,
			y,
			..Default::default()
		};
	}

	/// The rotation nearest to a Matroska `ProjectionPoseRoll`, or `None` when it is not finite.
	pub fn from_roll(roll: f64) -> Option<Self> {
		Self::from_degrees(-roll)
	}

	/// The `ProjectionPoseRoll` that declares this rotation, within its -180 to 180 range, or
	/// `None` for an upright picture, which needs no `Projection`.
	pub fn roll(self) -> Option<f64> {
		match self {
			Self::None => None,
			Self::Quarter => Some(-90.0),
			Self::Half => Some(180.0),
			Self::ThreeQuarter => Some(90.0),
		}
	}
}

/// The rotation of a file's video tracks, which the catalog holds once for all of them.
#[derive(Default)]
pub(crate) struct Shared(Option<Rotation>);

impl Shared {
	/// Add a track's rotation, returning whether it agrees with the tracks before it.
	#[must_use]
	pub fn agrees(&mut self, rotation: Rotation) -> bool {
		*self.0.get_or_insert(rotation) == rotation
	}

	/// Declare the rotation every track added shares in `catalog`, or nothing without a track.
	///
	/// Upright tracks clear only a rotation an earlier file declared, so video the caller rotates
	/// stays rotated.
	pub fn publish<E: crate::catalog::hang::CatalogExt>(
		&self,
		catalog: &mut crate::catalog::Producer<E>,
	) -> crate::Result<()> {
		let Some(rotation) = self.0 else {
			return Ok(());
		};
		catalog.import_rotation((rotation != Rotation::None).then(|| rotation.degrees()))
	}

	#[cfg(feature = "mp4")]
	/// The rotation every video track of `traks` shares.
	pub fn from_traks<'a>(traks: impl IntoIterator<Item = &'a mp4_atom::Trak>) -> Result<Self, super::isobmff::Error> {
		let mut shared = Self::default();
		for trak in traks {
			let (rotation, mirrored) = Rotation::from_matrix(&trak.tkhd.matrix);
			if mirrored {
				tracing::warn!(
					track_id = trak.tkhd.track_id,
					"the track mirrors its picture, which is not carried"
				);
			}
			if !shared.agrees(rotation) {
				return Err(super::isobmff::Error::RotationMismatch);
			}
		}
		Ok(shared)
	}
}

/// Warns that a container can't carry the catalog's rotation, each time the video becomes rotated.
#[derive(Default)]
pub(crate) struct Unsupported {
	rotated: bool,
}

impl Unsupported {
	/// Check the video a `container` export carries.
	pub fn check(&mut self, video: &Video, container: &'static str) {
		let rotation = Rotation::from_catalog(video).filter(|_| !video.renditions.is_empty());
		let rotated = rotation.is_some_and(|rotation| rotation != Rotation::None);
		if rotated && !self.rotated {
			tracing::warn!(
				container,
				rotation = video.rotation,
				"the container can't carry the video's rotation, so it plays unrotated"
			);
		}
		self.rotated = rotated;
	}
}
