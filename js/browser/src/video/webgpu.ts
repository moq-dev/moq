import { type Presentation, texturePresentationTransform } from "./presentation.ts";

// One oversized triangle covers the viewport, so there is no vertex buffer and no diagonal seam.
// The vertex stage maps each canvas coordinate to the frame coordinate it shows, which handles
// rotation and flip; the interpolation is exact because the map is affine.
const SHADER = /* wgsl */ `
struct Params {
	x: vec4<f32>,
	y: vec4<f32>,
	// Nonzero when the frame weaves two fields.
	interlaced: f32,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var samp: sampler;
@group(0) @binding(2) var frame: texture_external;

struct Vertex {
	@builtin(position) position: vec4<f32>,
	@location(0) uv: vec2<f32>,
}

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> Vertex {
	let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
	let p = vec3<f32>(uv, 1.0);
	var out: Vertex;
	out.position = vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
	out.uv = vec2<f32>(dot(params.x.xyz, p), dot(params.y.xyz, p));
	return out;
}

@fragment
fn fragment(in: Vertex) -> @location(0) vec4<f32> {
	let center = textureSampleBaseClampToEdge(frame, samp, in.uv).rgb;
	if (params.interlaced == 0.0) {
		return vec4<f32>(center, 1.0);
	}

	// Adjacent lines come from different fields, so anything that moved between them combs. A
	// [1 2 1] vertical blend hides it at the cost of some vertical detail.
	let line = vec2<f32>(0.0, 1.0 / f32(textureDimensions(frame).y));
	let above = textureSampleBaseClampToEdge(frame, samp, in.uv - line).rgb;
	let below = textureSampleBaseClampToEdge(frame, samp, in.uv + line).rgb;
	return vec4<f32>((above + 2.0 * center + below) * 0.25, 1.0);
}
`;

// GPUBufferUsage is a global only where WebGPU exists, so spell out the bits.
const UNIFORM = 0x40;
const COPY_DST = 0x08;

// The deprecated spelling Chrome shipped before GPUAdapterInfo carried it.
type LegacyAdapter = GPUAdapter & { isFallbackAdapter?: boolean };

// Watch and publish bundle separate copies. Share the probe per navigator.gpu across both.
// Destroying a device while another surface or an in-flight frame still uses it crashes
// Chrome's GPU process on macOS, so surfaces never destroy it.
const DEVICES = Symbol.for("@moq/browser/webgpu.device.v1");
type Devices = WeakMap<GPU, Promise<GPUDevice | string>>;
const realm = globalThis as { [DEVICES]?: Devices };
realm[DEVICES] ??= new WeakMap();
const shared = realm[DEVICES];

/**
 * Check WebGPU can render a `VideoFrame`, and return the shared device that passed.
 *
 * Concurrent callers share one probe. The device is reused until it is lost, then the next call
 * probes again. Resolves with a reason string when any check fails, so `"auto"` can log why it
 * fell back; a failure is not cached.
 */
export function probe(): Promise<GPUDevice | string> {
	const gpu = navigator.gpu;
	if (!gpu) return Promise.resolve("navigator.gpu is missing");

	const cached = shared.get(gpu);
	if (cached !== undefined) return cached;

	// A rejection becomes a reason too, so it falls back and is forgotten like any other failure.
	const pending = request(gpu).catch((err: unknown) => `probing WebGPU failed: ${err}`);
	shared.set(gpu, pending);

	// Registered before any caller sees the device, so a lost device is forgotten before the
	// renderers it wakes ask for a replacement.
	const forget = () => {
		if (shared.get(gpu) === pending) shared.delete(gpu);
	};
	void pending.then((device) => {
		if (typeof device === "string") forget();
		else void device.lost.then(forget);
	});

	return pending;
}

async function request(gpu: GPU): Promise<GPUDevice | string> {
	const adapter = await gpu.requestAdapter();
	if (!adapter) return "no adapter";
	if (adapter.info?.isFallbackAdapter ?? (adapter as LegacyAdapter).isFallbackAdapter) {
		return "the adapter is a software fallback";
	}

	let device: GPUDevice;
	try {
		device = await adapter.requestDevice();
	} catch (err) {
		return `requestDevice failed: ${err}`;
	}

	// An invalid import returns a texture instead of throwing, so catch it with an error scope too.
	const frame = new VideoFrame(new Uint8Array(4), { format: "RGBA", codedWidth: 1, codedHeight: 1, timestamp: 0 });
	device.pushErrorScope("validation");
	let thrown: unknown;
	try {
		device.importExternalTexture({ source: frame });
	} catch (err) {
		thrown = err;
	} finally {
		frame.close();
	}
	const invalid = await device.popErrorScope();

	if (thrown !== undefined || invalid) {
		// No caller has seen this device yet, so nothing can be using it.
		device.destroy();
		return `importExternalTexture(VideoFrame) failed: ${thrown ?? invalid?.message}`;
	}

	return device;
}

type Pipeline = { pipeline: GPURenderPipeline; sampler: GPUSampler };

// Each bundle keeps its own shader and uniform layout, even when sharing a device. Within
// a bundle every surface uses the realm's preferred format, so the device keys the pipeline.
const pipelines = new WeakMap<GPUDevice, Pipeline>();

function pipeline(device: GPUDevice): Pipeline {
	let entry = pipelines.get(device);
	if (!entry) {
		const module = device.createShaderModule({ code: SHADER });
		entry = {
			pipeline: device.createRenderPipeline({
				layout: "auto",
				vertex: { module, entryPoint: "vertex" },
				fragment: {
					module,
					entryPoint: "fragment",
					targets: [{ format: navigator.gpu.getPreferredCanvasFormat() }],
				},
				primitive: { topology: "triangle-list" },
			}),
			sampler: device.createSampler({ magFilter: "linear", minFilter: "linear" }),
		};
		pipelines.set(device, entry);
	}
	return entry;
}

/** Draws frames into a configured WebGPU canvas context through a shared device. */
export class Gpu {
	#context: GPUCanvasContext;
	#device: GPUDevice;
	#format: GPUTextureFormat;
	#colorSpace?: PredefinedColorSpace;

	#pipeline: GPURenderPipeline;
	#sampler: GPUSampler;
	#params: GPUBuffer;

	constructor(context: GPUCanvasContext, device: GPUDevice) {
		this.#context = context;
		this.#device = device;
		this.#format = navigator.gpu.getPreferredCanvasFormat();

		({ pipeline: this.#pipeline, sampler: this.#sampler } = pipeline(device));
		this.#params = device.createBuffer({ size: 48, usage: UNIFORM | COPY_DST });

		this.#configure("srgb");
	}

	#configure(colorSpace: PredefinedColorSpace) {
		if (this.#colorSpace === colorSpace) return;
		this.#colorSpace = colorSpace;
		this.#context.configure({ device: this.#device, format: this.#format, colorSpace, alphaMode: "opaque" });
	}

	/**
	 * Draw `frame`, or clear to black without one.
	 *
	 * Import, bind, encode, and submit happen with no `await` in between: the external texture
	 * expires once the frame is closed or the task ends.
	 */
	draw(frame: VideoFrame | undefined, presentation: Presentation | undefined) {
		// Render in the frame's own gamut so a Display P3 source is not clipped to sRGB. The DOM
		// typings list only the SDR primaries, so widen to compare against "smpte432" (Display P3).
		if (frame) {
			const primaries: string | null | undefined = frame.colorSpace?.primaries;
			this.#configure(primaries === "smpte432" ? "display-p3" : "srgb");
		}

		const encoder = this.#device.createCommandEncoder();
		const pass = encoder.beginRenderPass({
			colorAttachments: [
				{
					view: this.#context.getCurrentTexture().createView(),
					clearValue: { r: 0, g: 0, b: 0, a: 1 },
					loadOp: "clear",
					storeOp: "store",
				},
			],
		});

		if (frame) {
			const canvas = this.#context.canvas;
			const { x, y } = texturePresentationTransform({ width: canvas.width, height: canvas.height }, presentation);
			const interlaced = presentation?.interlaced ? 1 : 0;
			this.#device.queue.writeBuffer(this.#params, 0, new Float32Array([...x, 0, ...y, 0, interlaced, 0, 0, 0]));

			const texture = this.#device.importExternalTexture({ source: frame, colorSpace: this.#colorSpace });
			const group = this.#device.createBindGroup({
				layout: this.#pipeline.getBindGroupLayout(0),
				entries: [
					{ binding: 0, resource: { buffer: this.#params } },
					{ binding: 1, resource: this.#sampler },
					{ binding: 2, resource: texture },
				],
			});

			pass.setPipeline(this.#pipeline);
			pass.setBindGroup(0, group);
			pass.draw(3);
		}

		pass.end();
		this.#device.queue.submit([encoder.finish()]);
	}

	/** Release this surface's uniforms and canvas configuration, leaving the shared device alive. */
	close() {
		this.#params.destroy();
		this.#context.unconfigure();
	}
}
