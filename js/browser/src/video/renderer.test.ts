import { afterEach, beforeEach, describe, expect, it, onTestFinished } from "bun:test";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import { type Backend, Renderer, replaceCanvas } from "./renderer.ts";

type Kind = "2d" | "webgpu";

// A canvas that, like a real one, keeps the first kind of context it hands out.
class FakeCanvas {
	width = 640;
	height = 360;
	kind?: Kind;
	draws: unknown[][] = [];
	transforms: number[][] = [];
	configured: GPUCanvasConfiguration[] = [];
	unconfigured = 0;

	getContext(kind: Kind): unknown {
		if (this.kind && this.kind !== kind) return null;
		this.kind = kind;
		if (kind === "2d") {
			return {
				canvas: this,
				fillStyle: "",
				save: () => {},
				restore: () => {},
				fillRect: () => {},
				setTransform: (...matrix: number[]) => this.transforms.push(matrix),
				drawImage: (...args: unknown[]) => this.draws.push(args),
			};
		}
		return {
			canvas: this,
			configure: (config: GPUCanvasConfiguration) => this.configured.push(config),
			unconfigure: () => this.unconfigured++,
			getCurrentTexture: () => ({ createView: () => ({}) }),
		};
	}
}

type DeviceOptions = { importThrows?: boolean; importInvalid?: boolean };

// Just enough of a GPUDevice for the probe and one pipeline.
class FakeDevice {
	destroyed = false;
	draws = 0;
	pipelines = 0;
	imports: unknown[] = [];
	options: DeviceOptions;
	#lose!: (info: { reason: string; message: string }) => void;
	lost = new Promise<{ reason: string; message: string }>((resolve) => {
		this.#lose = resolve;
	});
	#invalid?: { message: string };

	constructor(options: DeviceOptions = {}) {
		this.options = options;
	}

	lose() {
		this.#lose({ reason: "unknown", message: "test" });
	}

	destroy() {
		this.destroyed = true;
		this.#lose({ reason: "destroyed", message: "" });
	}

	pushErrorScope() {
		this.#invalid = undefined;
	}

	async popErrorScope() {
		return this.#invalid ?? null;
	}

	importExternalTexture(descriptor: { source: unknown }) {
		if (this.options.importThrows) throw new Error("import failed");
		if (this.options.importInvalid) this.#invalid = { message: "invalid import" };
		this.imports.push(descriptor.source);
		return {};
	}

	createShaderModule() {
		return {};
	}

	createRenderPipeline() {
		this.pipelines++;
		return { getBindGroupLayout: () => ({}) };
	}

	createSampler() {
		return {};
	}

	createBuffer() {
		return { destroy: () => {} };
	}

	createBindGroup() {
		return {};
	}

	createCommandEncoder() {
		return {
			beginRenderPass: () => ({
				setPipeline: () => {},
				setBindGroup: () => {},
				draw: () => this.draws++,
				end: () => {},
			}),
			finish: () => ({}),
		};
	}

	queue = { writeBuffer: () => {}, submit: () => {} };
}

type AdapterOptions = {
	rejects?: boolean;
	fallback?: boolean;
	legacyFallback?: boolean;
	deviceThrows?: boolean;
	device?: DeviceOptions;
};

class Gpu {
	adapters: (AdapterOptions | null)[] = [];
	devices: FakeDevice[] = [];
	requests = 0;

	async requestAdapter() {
		this.requests++;
		const options = this.adapters.length > 1 ? this.adapters.shift() : this.adapters[0];
		if (!options) return null;
		if (options.rejects) throw new Error("adapter request failed");
		return {
			info: options.legacyFallback ? undefined : { isFallbackAdapter: options.fallback ?? false },
			isFallbackAdapter: options.legacyFallback,
			requestDevice: async () => {
				if (options.deviceThrows) throw new Error("no device");
				const device = new FakeDevice(options.device);
				this.devices.push(device);
				return device;
			},
		};
	}

	getPreferredCanvasFormat() {
		return "bgra8unorm";
	}
}

function frame(timestamp = 1_000): VideoFrame {
	return {
		timestamp,
		colorSpace: { primaries: "bt709" },
		clone() {
			return this;
		},
		close() {},
	} as unknown as VideoFrame;
}

describe("Renderer", () => {
	let callbacks: Signal<Map<number, FrameRequestCallback>>;
	let nextCallback: number;
	let gpu: Gpu;
	const saved = new Map<string, PropertyDescriptor | undefined>();

	function stub(target: object, key: string, value: unknown) {
		const id = `${target === globalThis ? "global" : "navigator"}.${key}`;
		if (!saved.has(id)) saved.set(id, Object.getOwnPropertyDescriptor(target, key));
		Object.defineProperty(target, key, { configurable: true, writable: true, value });
	}

	beforeEach(() => {
		callbacks = new Signal(new Map());
		nextCallback = 0;
		gpu = new Gpu();

		stub(globalThis, "requestAnimationFrame", (callback: FrameRequestCallback) => {
			const id = ++nextCallback;
			callbacks.mutate((pending) => pending.set(id, callback));
			return id;
		});
		stub(globalThis, "cancelAnimationFrame", (id: number) => callbacks.mutate((pending) => pending.delete(id)));
		stub(
			globalThis,
			"VideoFrame",
			class {
				close() {}
			},
		);
		stub(navigator, "gpu", gpu);
	});

	afterEach(() => {
		for (const [id, descriptor] of saved) {
			const [scope, key] = id.split(".");
			const target = scope === "global" ? globalThis : navigator;
			if (descriptor) Object.defineProperty(target, key, descriptor);
			else Reflect.deleteProperty(target, key);
		}
		saved.clear();
	});

	// Each renderer requests a frame only once its surface is ready, including after device loss.
	async function waitForPaint(count = 1) {
		while (callbacks.peek().size < count) await callbacks.changed();
	}

	function paint(): number {
		const pending = callbacks.peek();
		callbacks.set(new Map());
		for (const callback of pending.values()) callback(0);
		return pending.size;
	}

	function create(canvas: FakeCanvas | Signal<FakeCanvas | undefined>, backend: Backend = "auto") {
		return new Renderer({
			canvas: canvas as unknown as Signal<HTMLCanvasElement | undefined>,
			frame: frame(),
			backend,
		});
	}

	it("an empty draw cannot renew the canvas replacement budget", async () => {
		let current: HTMLCanvasElement;
		const make = (): HTMLCanvasElement => {
			const canvas = Object.assign(new FakeCanvas(), {
				cloneNode: () => make(),
				replaceWith: (next: Node) => {
					current = next as HTMLCanvasElement;
				},
			}) as unknown as HTMLCanvasElement;
			return canvas;
		};
		current = make();
		for (let i = 0; i < 3; i++) {
			expect(replaceCanvas(current)).toBe(true);
		}
		const renderer = new Renderer({ canvas: current, frame: undefined, backend: "2d" });
		try {
			await waitForPaint();
			expect(paint()).toBe(1);
			expect(replaceCanvas(current)).toBe(false);
		} finally {
			renderer.close();
		}
	});

	it("shares a device across bundles but compiles a pipeline per bundle", async () => {
		gpu.adapters = [{}];
		// Distinct module URLs simulate the copies bundled into watch and publish.
		const load = (name: string): Promise<typeof import("./webgpu.ts")> => import(`./webgpu.ts?bundle=${name}`);
		const watch = await load("watch");
		const publish = await load("publish");
		expect(watch.Gpu).not.toBe(publish.Gpu);

		const pending = watch.probe();
		expect(publish.probe()).toBe(pending);
		const device = await pending;
		if (typeof device === "string") throw new Error(device);
		expect(await publish.probe()).toBe(device);
		expect(gpu.requests).toBe(1);
		expect(gpu.devices).toHaveLength(1);

		for (const { Gpu } of [watch, watch, publish, publish]) {
			const surface = new Gpu(new FakeCanvas().getContext("webgpu") as GPUCanvasContext, device);
			surface.draw(frame(), undefined);
			surface.close();
		}
		expect(gpu.devices[0].pipelines).toBe(2);
		expect(gpu.devices[0].draws).toBe(4);
	});

	it.each(["2d", "webgpu"] as const)(
		"owns a frame across animation, redraw and cancellation with %s",
		async (backend) => {
			gpu.adapters = [{}];
			const released: number[] = [];
			let next = 0;
			function owned(): VideoFrame {
				const id = ++next;
				return {
					...frame(),
					clone() {
						if (released.includes(id)) throw new Error("clone after close");
						return owned();
					},
					close() {
						released.push(id);
					},
				} as VideoFrame;
			}
			const original = owned();
			const source = new Signal(original);
			const display = new Signal({ width: 20, height: 20 });
			const renderer = new Renderer({
				canvas: new FakeCanvas() as unknown as HTMLCanvasElement,
				backend,
				frame: source,
				display,
			});
			try {
				await waitForPaint();
				original.close();
				paint();
				display.set({ width: 30, height: 30 });
				await waitForPaint();
				paint();
				const latest = owned();
				source.set(latest);
				await waitForPaint();
				latest.close();
			} finally {
				renderer.close();
			}
			expect(paint()).toBe(0);
			expect(released.sort()).toEqual(Array.from({ length: next }, (_, i) => i + 1).sort());
		},
	);

	it("picks WebGPU where it can import a VideoFrame", async () => {
		gpu.adapters = [{}];
		const canvas = new FakeCanvas();
		const renderer = create(canvas);
		try {
			await waitForPaint();
			expect(canvas.kind).toBe("webgpu");
			expect(paint()).toBe(1);
			expect(gpu.devices).toHaveLength(1);
			expect(gpu.devices[0].draws).toBe(1);
			expect(renderer.out.frame.peek()?.timestamp).toBe(1_000);
		} finally {
			renderer.close();
		}
		expect(gpu.devices[0].destroyed).toBe(false);
		expect(canvas.unconfigured).toBe(1);
	});

	it("shares one device across renderers and keeps it when one closes", async () => {
		gpu.adapters = [{}];
		const first = new FakeCanvas();
		const second = new FakeCanvas();
		const a = create(first);
		const b = create(second);
		try {
			await waitForPaint(2);
			expect(gpu.requests).toBe(1);
			expect(gpu.devices).toHaveLength(1);
			expect(paint()).toBe(2);
			expect(gpu.devices[0].draws).toBe(2);

			a.close();
			expect(first.unconfigured).toBe(1);
			expect(second.unconfigured).toBe(0);
			expect(gpu.devices[0].destroyed).toBe(false);

			// A later renderer reuses the live device instead of probing again.
			const c = create(new FakeCanvas());
			try {
				await waitForPaint();
				expect(gpu.requests).toBe(1);
				expect(paint()).toBe(1);
				expect(gpu.devices[0].draws).toBe(3);
			} finally {
				c.close();
			}
		} finally {
			a.close();
			b.close();
		}
		expect(gpu.devices[0].destroyed).toBe(false);
	});

	it("moves every surviving renderer to one replacement when the shared device is lost", async () => {
		gpu.adapters = [{}];
		const first = new FakeCanvas();
		const second = new FakeCanvas();
		const a = create(first);
		const b = create(second);
		try {
			await waitForPaint(2);
			expect(paint()).toBe(2);

			gpu.devices[0].lose();
			await waitForPaint(2);

			expect(gpu.requests).toBe(2);
			expect(gpu.devices).toHaveLength(2);
			expect(paint()).toBe(2);
			expect(gpu.devices[1].draws).toBe(2);
			expect(first.configured.at(-1)?.device).toBe(gpu.devices[1] as unknown as GPUDevice);
			expect(second.configured.at(-1)?.device).toBe(gpu.devices[1] as unknown as GPUDevice);
		} finally {
			a.close();
			b.close();
		}
		expect(gpu.devices[1].destroyed).toBe(false);
	});

	it("probes again after a failed probe", async () => {
		gpu.adapters = [null];
		const a = create(new FakeCanvas());
		await waitForPaint();
		a.close();

		gpu.adapters = [{}];
		const canvas = new FakeCanvas();
		const b = create(canvas);
		try {
			await waitForPaint();
			expect(gpu.requests).toBe(2);
			expect(canvas.kind).toBe("webgpu");
		} finally {
			b.close();
		}
	});

	const fallbacks: [string, () => void][] = [
		["navigator.gpu is missing", () => stub(navigator, "gpu", undefined)],
		["there is no adapter", () => (gpu.adapters = [null])],
		["the adapter request rejects", () => (gpu.adapters = [{ rejects: true }])],
		["the adapter is a software fallback", () => (gpu.adapters = [{ fallback: true }])],
		["the legacy adapter is a software fallback", () => (gpu.adapters = [{ legacyFallback: true }])],
		["requestDevice fails", () => (gpu.adapters = [{ deviceThrows: true }])],
		["the import throws", () => (gpu.adapters = [{ device: { importThrows: true } }])],
		["the import is invalid", () => (gpu.adapters = [{ device: { importInvalid: true } }])],
	];

	it.each(fallbacks)("falls back to Canvas2D when %s", async (_, setup) => {
		setup();
		const canvas = new FakeCanvas();
		const renderer = create(canvas);
		try {
			await waitForPaint();
			expect(canvas.kind).toBe("2d");
			expect(paint()).toBe(1);
			expect(canvas.draws).toHaveLength(1);
			expect(renderer.out.error.peek()).toBeUndefined();
			for (const device of gpu.devices) expect(device.destroyed).toBe(true);
		} finally {
			renderer.close();
		}
	});

	it.each(fallbacks)('refuses an explicit "webgpu" when %s', async (_, setup) => {
		setup();
		const canvas = new FakeCanvas();
		const renderer = create(canvas, "webgpu");
		try {
			await renderer.out.error.changed();
			expect(renderer.out.error.peek()?.name).toBe("NotSupportedError");
			expect(canvas.kind).toBeUndefined();
			expect(paint()).toBe(0);
		} finally {
			renderer.close();
		}
	});

	it.each(["initial", "replacement"])("can switch to 2d during a pending %s WebGPU probe", async (phase) => {
		onTestFinished(new Manual().install().close);
		gpu.adapters = [{}];
		const started = Promise.withResolvers<void>();
		const blockProbe = () => {
			gpu.requestAdapter = () => {
				started.resolve();
				return new Promise<never>(() => {});
			};
		};
		if (phase === "initial") blockProbe();
		const canvas = new Signal(new FakeCanvas());
		const backend = new Signal<Backend>("auto");
		const renderer = new Renderer({
			canvas: canvas as unknown as Signal<HTMLCanvasElement>,
			frame: frame(),
			backend,
		});
		try {
			if (phase === "replacement") {
				await waitForPaint();
				paint();
				blockProbe();
				gpu.devices[0].lose();
			}
			await started.promise;
			canvas.set(new FakeCanvas());
			backend.set("2d");
			await waitForPaint();
			paint();
			expect(canvas.peek().draws).toHaveLength(1);
		} finally {
			renderer.close();
		}
	});

	it('never probes WebGPU for "2d"', async () => {
		gpu.adapters = [{}];
		const canvas = new FakeCanvas();
		const renderer = create(canvas, "2d");
		try {
			await waitForPaint();
			expect(gpu.requests).toBe(0);
			expect(canvas.kind).toBe("2d");
			expect(paint()).toBe(1);
		} finally {
			renderer.close();
		}
	});

	it("replaces a lost device and keeps drawing", async () => {
		gpu.adapters = [{}];
		const canvas = new FakeCanvas();
		const renderer = create(canvas);
		try {
			await waitForPaint();
			expect(paint()).toBe(1);

			gpu.devices[0].lose();
			await waitForPaint();

			expect(gpu.devices).toHaveLength(2);
			expect(renderer.out.error.peek()).toBeUndefined();
			expect(paint()).toBe(1);
			expect(gpu.devices[1].draws).toBe(1);
			expect(canvas.configured.at(-1)?.device).toBe(gpu.devices[1] as unknown as GPUDevice);
		} finally {
			renderer.close();
		}
		expect(gpu.devices[1].destroyed).toBe(false);
	});

	it("reports InvalidStateError when no device replaces a lost one, and recovers on a fresh canvas", async () => {
		gpu.adapters = [{}];
		const canvas = new Signal<FakeCanvas | undefined>(new FakeCanvas());
		const renderer = create(canvas);
		try {
			await waitForPaint();
			expect(paint()).toBe(1);

			gpu.adapters = [null];
			gpu.devices[0].lose();
			await renderer.out.error.changed();

			expect(renderer.out.error.peek()?.name).toBe("InvalidStateError");
			expect(paint()).toBe(0);

			// The lost canvas only hands out WebGPU, so recovery is a fresh canvas, which "auto"
			// draws to with Canvas2D while WebGPU is gone.
			const fresh = new FakeCanvas();
			canvas.set(fresh);
			await waitForPaint();

			expect(renderer.out.error.peek()).toBeUndefined();
			expect(fresh.kind).toBe("2d");
			expect(paint()).toBe(1);
			expect(fresh.draws).toHaveLength(1);
		} finally {
			renderer.close();
		}
	});

	it("reports InvalidStateError for a canvas that holds another kind of context", async () => {
		const canvas = new FakeCanvas();
		canvas.getContext("webgpu");
		const renderer = create(canvas, "2d");
		try {
			await renderer.out.error.changed();
			expect(renderer.out.error.peek()?.name).toBe("InvalidStateError");
		} finally {
			renderer.close();
		}
	});

	it("skips drawing while a canvas is 0x0", async () => {
		const canvas = new FakeCanvas();
		canvas.width = 0;
		canvas.height = 0;
		const renderer = create(canvas, "2d");
		try {
			await waitForPaint();
			expect(paint()).toBe(1);
			expect(canvas.draws).toHaveLength(0);
			expect(renderer.out.frame.peek()).toBeUndefined();
		} finally {
			renderer.close();
		}
	});

	it("draws when a zero-sized canvas is resized before its animation callback", async () => {
		const canvas = new FakeCanvas();
		canvas.width = 0;
		canvas.height = 0;
		const renderer = create(canvas, "2d");
		try {
			await waitForPaint();
			canvas.width = 640;
			canvas.height = 360;
			paint();
			expect(canvas.draws).toHaveLength(1);
		} finally {
			renderer.close();
		}
	});

	it("repaints with the new presentation", async () => {
		const canvas = new FakeCanvas();
		const presentation = new Signal({ rotation: 0 });
		const renderer = new Renderer({
			canvas: canvas as unknown as HTMLCanvasElement,
			frame: frame(),
			presentation,
			backend: "2d",
		});
		try {
			await waitForPaint();
			expect(paint()).toBe(1);

			presentation.set({ rotation: 90 });
			await waitForPaint();

			expect(paint()).toBe(1);
			expect(canvas.transforms.at(-1)).toEqual([0, 1, -1, 0, 640, 0]);
			expect(canvas.draws.at(-1)?.slice(1)).toEqual([0, 0, 360, 640]);
		} finally {
			renderer.close();
		}
	});
});
