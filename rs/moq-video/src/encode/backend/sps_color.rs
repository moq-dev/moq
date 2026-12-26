//! Declares the color space in H.264 parameter sets an encoder left untagged.

use bytes::Bytes;
use kodecs_h264::{Colour, Error, Sps, VideoSignal, Vui};
use moq_mux::codec::annexb::find_start_code;

use crate::color::{CodePoints, Range};
use crate::{Color, Size};

/// Makes every SPS of an encoder's H.264 output declare `color`.
pub(super) struct SpsColor {
	color: Color,
	/// The last SPS seen, so one repeated on every IDR is parsed (or fails) once.
	last: Option<Seen>,
}

struct Seen {
	/// The NAL unit as the encoder wrote it, without a start code.
	raw: Vec<u8>,
	/// What [`rewrite`] made of it, or `None` to pass it through.
	rewritten: Option<Vec<u8>>,
}

impl SpsColor {
	pub(super) fn new(color: Color) -> Self {
		Self { color, last: None }
	}

	/// The Annex-B access unit with its SPS declaring the color, and every other
	/// NAL unit as it was. `encoder` names the source of an SPS that cannot be
	/// rewritten, which is logged once and left alone.
	pub(super) fn declare(&mut self, unit: Bytes, encoder: &str) -> Bytes {
		let mut out = Vec::new();
		// How much of `unit` is already in `out`.
		let mut copied = 0;
		let mut at = 0;
		while let Some((offset, len)) = find_start_code(&unit[at..]) {
			let start = at + offset;
			at = start + len;
			match unit.get(at).map(|header| header & 0x1f) {
				Some(7) => {}
				// Parameter sets precede the first slice, so skip scanning the slices.
				Some(1..=5) => break,
				_ => continue,
			}
			let Ok(Some(raw)) = kodecs_h264::split_annex_b(&mut &unit[start..], usize::MAX) else {
				break;
			};
			let end = at + raw.len();
			if let Some(sps) = self.lookup(raw, encoder) {
				out.reserve(unit.len() - copied + sps.len());
				out.extend_from_slice(&unit[copied..start]);
				out.extend_from_slice(sps);
				copied = end;
			}
			at = end;
		}
		if copied == 0 {
			return unit;
		}
		out.extend_from_slice(&unit[copied..]);
		out.into()
	}

	/// The replacement for `raw`, or `None` to keep it.
	fn lookup(&mut self, raw: &[u8], encoder: &str) -> Option<&[u8]> {
		if self.last.as_ref().is_none_or(|seen| seen.raw != raw) {
			let rewritten = rewrite(raw, self.color).unwrap_or_else(|error| {
				tracing::warn!(%error, encoder, "cannot declare the color space in this H.264 SPS");
				None
			});
			self.last = Some(Seen {
				raw: raw.to_vec(),
				rewritten,
			});
		}
		self.last.as_ref()?.rewritten.as_deref()
	}
}

/// The SPS NAL unit `nal` declaring `color`, start code included, or `None` when
/// it already does.
fn rewrite(nal: &[u8], color: Color) -> Result<Option<Vec<u8>>, Error> {
	let mut sps = Sps::parse(nal, usize::MAX)?;
	let signal = sps.vui.as_ref().and_then(|vui| vui.video_signal);
	if signal.is_some_and(|signal| declares(&signal, color)) {
		return Ok(None);
	}

	let codes = color.code_points();
	let vui = sps.vui.get_or_insert(Vui {
		aspect_ratio: None,
		overscan_appropriate: None,
		video_signal: None,
		chroma_loc: None,
		timing: None,
		nal_hrd: None,
		vcl_hrd: None,
		low_delay_hrd: false,
		pic_struct_present: false,
		restriction: None,
	});
	vui.video_signal = Some(VideoSignal {
		// 5 is "unspecified" (Table E-2).
		video_format: signal.map_or(5, |signal| signal.video_format),
		full_range: color.range == Range::Full,
		colour: Some(Colour {
			primaries: codes.primaries,
			transfer: codes.transfer,
			matrix: codes.matrix,
		}),
	});
	let mut out = Vec::new();
	sps.write(nal[0] >> 5, &mut out)?;
	Ok(Some(out))
}

/// Whether `signal` names `color` in full, under any of the code points that
/// share a definition.
fn declares(signal: &VideoSignal, color: Color) -> bool {
	let Some(colour) = signal.colour else { return false };
	let codes = CodePoints {
		primaries: colour.primaries,
		transfer: colour.transfer,
		matrix: colour.matrix,
	};
	// 2 is "unspecified", which leaves a decoder guessing.
	if [codes.primaries, codes.transfer, codes.matrix].contains(&2) {
		return false;
	}
	let range = match signal.full_range {
		true => Range::Full,
		false => Range::Limited,
	};
	// The size only fills in unspecified code points, of which there are none.
	Color::from_code_points(Some(codes), range, Size::default()) == Some(color)
}

#[cfg(test)]
mod test;
