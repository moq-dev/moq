//! Single-rate deinterlacing before a decoded picture is shared or scaled.

use crate::I420;
use crate::decode::backend::Scan;

/// How to turn decoded fields into one progressive picture at the original timestamp.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Deinterlace {
	/// Filter pictures marked interlaced by the catalog, bitstream or decoder.
	#[default]
	Auto,
	/// Leave decoded pictures untouched, even if they contain two fields.
	Off,
	/// Filter every picture, including combed video labelled progressive.
	Always,
}

impl Deinterlace {
	/// The catalog applies to every picture, even when the bitstream omits the flag.
	pub(crate) fn for_stream(self, interlaced: bool) -> Self {
		match self {
			Self::Auto if interlaced => Self::Always,
			other => other,
		}
	}

	pub(crate) fn filter(self, interlaced: bool, scan: Scan) -> bool {
		match scan {
			#[cfg(all(target_os = "linux", feature = "nvidia"))]
			Scan::Handled => false,
			#[cfg(target_os = "windows")]
			Scan::Interlaced => self != Self::Off,
			Scan::Unknown => self.for_stream(interlaced) == Self::Always,
		}
	}
}

/// Keep the top field. Replace each missing row by the midpoint of its
/// neighbours in that field, extending the last row at the bottom edge.
/// I420 chroma has its own alternating field rows, possibly an odd count.
pub(crate) fn interpolate(pixels: &mut I420) {
	let width = pixels.width as usize;
	let (y, chroma) = pixels.data.split_at_mut(width * pixels.height as usize);
	let (u, v) = chroma.split_at_mut(chroma.len() / 2);
	for (plane, stride) in [(y, width), (u, width / 2), (v, width / 2)] {
		let mut rows = plane.chunks_exact_mut(stride);
		let Some(mut above) = rows.next() else { continue };
		while let Some(row) = rows.next() {
			let Some(below) = rows.next() else {
				row.copy_from_slice(above);
				break;
			};
			for ((out, a), b) in row.iter_mut().zip(above.iter()).zip(below.iter()) {
				*out = a.midpoint(*b);
			}
			above = below;
		}
	}
}

#[cfg(test)]
mod test;
