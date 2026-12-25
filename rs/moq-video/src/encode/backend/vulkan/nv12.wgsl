// Source of the checked-in nv12.spv, which convert.rs embeds so this crate needs
// no shader compiler. Regenerate it after any edit here, from this directory:
//   cargo install naga-cli --version 31.0.1 --locked --root /tmp/naga
//   /tmp/naga/bin/naga --spirv-version 1.3 nv12.wgsl nv12.spv

// Four adjacent luma pixels and their two chroma pairs pack into whole u32s.
struct Conversion {
    visible: vec2<u32>,
    coded: vec2<u32>,
    y: vec4<f32>,
    u: vec4<f32>,
    v: vec4<f32>,
}

var<immediate> conversion: Conversion;
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var<storage, read_write> output: array<u32>;

// A downscale averages a grid of bilinear taps, each covering two source
// texels per axis, so no source texel is skipped.
fn pixel(x: u32, y: u32) -> vec3<f32> {
    let position = vec2<f32>(min(vec2(x, y), conversion.visible - 1u));
    let visible = vec2<f32>(conversion.visible);
    let taps = max(vec2<u32>(ceil(vec2<f32>(textureDimensions(source)) / visible / 2.0)), vec2(1u));
    var sum = vec3(0.0);
    for (var i = 0u; i < taps.x; i++) {
        for (var j = 0u; j < taps.y; j++) {
            let uv = (position + (vec2<f32>(vec2(i, j)) + 0.5) / vec2<f32>(taps)) / visible;
            sum += textureSampleLevel(source, linear_sampler, uv, 0.0).rgb;
        }
    }
    return sum / f32(taps.x * taps.y);
}

fn quantize(weights: vec4<f32>, rgb: vec3<f32>) -> u32 {
    return u32(clamp(round(dot(weights.xyz, rgb) * 255.0 + weights.w), 0.0, 255.0));
}

@compute @workgroup_size(8, 8)
fn convert(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x * 4u >= conversion.coded.x || id.y * 2u >= conversion.coded.y) {
        return;
    }
    let stride = conversion.coded.x / 4u;
    var top = 0u;
    var bottom = 0u;
    var chroma = 0u;
    for (var pair = 0u; pair < 2u; pair++) {
        let x = id.x * 4u + pair * 2u;
        let y = id.y * 2u;
        let a = pixel(x, y);
        let b = pixel(x + 1u, y);
        let c = pixel(x, y + 1u);
        let d = pixel(x + 1u, y + 1u);
        let shift = 16u * pair;
        top |= (quantize(conversion.y, a) | (quantize(conversion.y, b) << 8u)) << shift;
        bottom |= (quantize(conversion.y, c) | (quantize(conversion.y, d) << 8u)) << shift;
        let average = (a + b + c + d) * 0.25;
        let uv = quantize(conversion.u, average) | (quantize(conversion.v, average) << 8u);
        chroma |= uv << shift;
    }
    let luma = id.y * 2u * stride + id.x;
    output[luma] = top;
    output[luma + stride] = bottom;
    output[(conversion.coded.y + id.y) * stride + id.x] = chroma;
}
