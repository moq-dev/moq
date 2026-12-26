use super::*;

/// Convert one YUV triple through the same math the shader runs, so the
/// expectations below read as pixels rather than matrix entries.
fn convert(color: Color, yuv: [f32; 3]) -> [f32; 3] {
	let u: [f32; 16] = bytemuck::cast(Conversion::new(color).to_bytes());
	let offset = [u[12], u[13], u[14]];
	let (y, cb, cr) = (yuv[0] - offset[0], yuv[1] - offset[1], yuv[2] - offset[2]);
	[
		u[0] * y + u[4] * cb + u[8] * cr,
		u[1] * y + u[5] * cb + u[9] * cr,
		u[2] * y + u[6] * cb + u[10] * cr,
	]
}

fn assert_rgb(actual: [f32; 3], expected: [f32; 3]) {
	for (a, e) in actual.iter().zip(expected.iter()) {
		assert!((a - e).abs() < 0.01, "got {actual:?}, expected {expected:?}");
	}
}

#[test]
fn limited_range_black_and_white_reach_the_full_rgb_range() {
	// The whole point of the range scaling: code 16 is black, 235 is white.
	for color in [Color::BT601, Color::BT709] {
		assert_rgb(convert(color, [16.0 / 255.0, 0.5, 0.5]), [0.0, 0.0, 0.0]);
		assert_rgb(convert(color, [235.0 / 255.0, 0.5, 0.5]), [1.0, 1.0, 1.0]);
	}
}

#[test]
fn full_range_maps_zero_and_one_straight_through() {
	for color in [
		Color::BT601.with_range(Range::Full),
		Color::BT709.with_range(Range::Full),
	] {
		assert_rgb(convert(color, [0.0, 0.5, 0.5]), [0.0, 0.0, 0.0]);
		assert_rgb(convert(color, [1.0, 0.5, 0.5]), [1.0, 1.0, 1.0]);
	}
}

#[test]
fn primaries_round_trip_through_the_matrix() {
	// Encode each primary to YUV with the forward matrix, then check the
	// shader's inverse brings it back. Catches a transposed or mis-scaled
	// column, which a grayscale-only test would miss.
	for color in [
		Color::BT601.with_range(Range::Full),
		Color::BT709.with_range(Range::Full),
		Color::BT709,
	] {
		let (kr, kb) = color.matrix.weights();
		let kg = 1.0 - kr - kb;
		let (scale, offset) = match color.range {
			Range::Limited => (219.0 / 255.0, 16.0 / 255.0),
			Range::Full => (1.0, 0.0),
		};
		let chroma_scale = match color.range {
			Range::Limited => 224.0 / 255.0,
			Range::Full => 1.0,
		};

		for rgb in [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [0.3, 0.6, 0.9]] {
			let luma = kr * rgb[0] + kg * rgb[1] + kb * rgb[2];
			let yuv = [
				luma * scale + offset,
				(rgb[2] - luma) / (2.0 * (1.0 - kb)) * chroma_scale + 0.5,
				(rgb[0] - luma) / (2.0 * (1.0 - kr)) * chroma_scale + 0.5,
			];
			assert_rgb(convert(color, yuv), rgb);
		}
	}
}

#[test]
fn the_default_passes_rgb_through() {
	let u: [f32; 16] = bytemuck::cast(Conversion::default().to_bytes());
	let rgb = [0.25, 0.5, 0.75];
	for (row, expected) in rgb.into_iter().enumerate() {
		let actual: f32 = (0..3)
			.map(|column| u[column * 4 + row] * (rgb[column] - u[12 + column]))
			.sum();
		assert_eq!(actual, expected);
	}
}

/// The snippet compiles on its own, and its struct is laid out as the bytes are.
#[test]
fn the_wgsl_matches_the_bytes() {
	use wgpu::naga::{TypeInner, front::wgsl, valid};

	let module = wgsl::parse_str(Conversion::WGSL).expect("the snippet parses");
	valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::empty())
		.validate(&module)
		.expect("the snippet validates");

	assert!(
		module
			.functions
			.iter()
			.any(|(_, function)| function.name.as_deref() == Some("moq_yuv_to_rgb"))
	);
	let (_, conversion) = module
		.types
		.iter()
		.find(|(_, ty)| ty.name.as_deref() == Some("MoqConversion"))
		.expect("the snippet declares the struct");
	let TypeInner::Struct { members, span } = &conversion.inner else {
		panic!("MoqConversion is a struct");
	};
	assert_eq!(*span as usize, Conversion::default().to_bytes().len());
	let offsets: Vec<_> = members
		.iter()
		.map(|member| (member.name.as_deref(), member.offset))
		.collect();
	assert_eq!(offsets, [(Some("matrix"), 0), (Some("offset"), 48)]);
}
