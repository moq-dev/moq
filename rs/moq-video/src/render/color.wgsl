// The YUV to RGB conversion for one color space, as `render::Conversion` fills it.
struct MoqConversion {
	// Columns multiply Y, U and V respectively.
	matrix: mat3x3<f32>,
	// Subtracted from (Y, U, V) before the multiply: the black level and the
	// chroma midpoint.
	offset: vec4<f32>,
}

// Convert one (Y, U, V) sample to gamma-encoded R'G'B', the encoding the samples
// arrived in: this converts between color models, not between transfer functions.
fn moq_yuv_to_rgb(yuv: vec3<f32>, conversion: MoqConversion) -> vec3<f32> {
	let rgb = conversion.matrix * (yuv - conversion.offset.xyz);
	return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

