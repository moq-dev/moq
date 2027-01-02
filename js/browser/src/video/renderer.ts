import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import { Canvas2D } from "./canvas2d.ts";
import type { Dimensions, Presentation } from "./presentation.ts";
import { Gpu, probe } from "./webgpu.ts";

/**
 * Which graphics API draws the frames.
 *
 * - `"auto"`: WebGPU where it can render a `VideoFrame`, else Canvas2D. Logs the choice.
 * - `"webgpu"`: WebGPU only; reports a `NotSupportedError` where it is missing.
 * - `"2d"`: Canvas2D only.
 */
export type Backend = "auto" | "webgpu" | "2d";

/** A canvas the renderer can draw into, on the main thread or in a worker. */
export type Canvas = HTMLCanvasElement | OffscreenCanvas;

/** Signals the renderer reads. */
export type RendererInput = {
	/** The canvas to draw into. A new canvas clears {@link RendererOutput.error} and selects again. */
	canvas: Getter<Canvas | undefined>;
	/** The frame to draw. Borrowed: the renderer clones what it keeps. */
	frame: Getter<VideoFrame | undefined>;
	/** The canvas size in pixels. Undefined leaves the canvas size alone. */
	display: Getter<Dimensions | undefined>;
	/** How to draw the frame: deinterlaced if needed, then rotated clockwise, then optionally mirrored. */
	presentation: Getter<Presentation | undefined>;
	/** Which graphics API to draw with. Defaults to `"auto"`. */
	backend: Getter<Backend>;
};

/** Constructor options for {@link Renderer}. */
export type RendererProps = Inputs<RendererInput> & {
	/** Draw on the next refresh (default), or as soon as the media clock releases a picture. */
	timing?: "animation" | "media";
};

/** Signals the renderer writes. */
export type RendererOutput = {
	/** The most recently painted frame, owned by the renderer and closed when replaced. */
	frame: Getter<VideoFrame | undefined>;
	/**
	 * Why drawing stopped, or undefined while healthy. Branch on its `name`:
	 *
	 * - `"NotSupportedError"`: `"webgpu"` was requested where WebGPU cannot render a `VideoFrame`.
	 * - `"InvalidStateError"`: the canvas cannot be drawn to anymore, because the GPU went away with
	 *   no replacement or the canvas already holds another kind of context. Pass a fresh canvas to recover.
	 */
	error: Getter<Error | undefined>;
};

type Surface = Gpu | Canvas2D;

/** Maximum automatic canvas replacements after a terminal graphics error. */
const MAX_CANVAS_SWAPS = 3;
const CANVAS_SWAPS = new WeakMap<object, number>();

/** Replace a failed HTML canvas, returning false after the bounded recovery budget is spent. */
/** @internal */
export function replaceCanvas(canvas: HTMLCanvasElement): boolean {
	const swaps = CANVAS_SWAPS.get(canvas) ?? 0;
	if (swaps >= MAX_CANVAS_SWAPS) return false;
	const fresh = canvas.cloneNode() as HTMLCanvasElement;
	CANVAS_SWAPS.set(fresh, swaps + 1);
	canvas.replaceWith(fresh);
	return true;
}

function canvasHealthy(canvas: Canvas | undefined): void {
	if (canvas) CANVAS_SWAPS.delete(canvas);
}

/**
 * Draws video frames into a canvas through WebGPU or Canvas2D.
 *
 * The graphics API is chosen once per canvas, before touching it, since a canvas keeps the first
 * kind of context it hands out. A lost GPU device is replaced; with no replacement the renderer
 * stops and reports an `InvalidStateError` rather than switching APIs on a canvas it already drew to.
 */
export class Renderer {
	/** Inputs wired into the renderer. */
	readonly in: Readonlys<RendererInput>;

	readonly #out = {
		frame: new Signal<VideoFrame | undefined>(undefined),
		error: new Signal<Error | undefined>(undefined),
	};
	/** The painted frame and error state. */
	readonly out: Readonlys<RendererOutput> = this.#out;

	#surface = new Signal<Surface | undefined>(undefined);
	readonly #timing: "animation" | "media";
	#signals = new Effect();

	constructor(props?: RendererProps) {
		this.in = {
			canvas: getter(props?.canvas),
			frame: getter(props?.frame),
			display: getter(props?.display),
			presentation: getter(props?.presentation),
			backend: getter(props?.backend ?? "auto"),
		};

		this.#timing = props?.timing ?? "animation";
		this.#signals.run(this.#runSurface.bind(this));
		this.#signals.run((effect) => {
			const frame = effect.get(this.in.frame)?.clone();
			effect.cleanup(() => frame?.close());
			effect.run((draw) => this.#runRender(draw, frame));
		});
	}

	#runSurface(effect: Effect): void {
		const canvas = effect.get(this.in.canvas);
		const backend = effect.get(this.in.backend);

		this.#out.error.set(undefined);
		if (!canvas) return;

		if (backend === "2d") {
			this.#use2d(effect, canvas);
			return;
		}

		effect.spawn(async () => {
			const device = await effect.race([probe()]);
			if (device === undefined || effect.abort.aborted) return;

			if (typeof device === "string") {
				if (backend === "webgpu") {
					console.error(`[video] backend="webgpu" is unsupported: ${device}`);
					this.#out.error.set(
						new DOMException(`WebGPU cannot render a VideoFrame: ${device}`, "NotSupportedError"),
					);
					return;
				}

				console.debug(`[video] rendering with Canvas2D: ${device}`);
				this.#use2d(effect, canvas);
				return;
			}

			// getContext overloads do not resolve on a union receiver, so name the result.
			const context = canvas.getContext("webgpu") as GPUCanvasContext | null;
			if (!context) {
				// Only "auto" may fall back, and only because nothing has drawn to the canvas through
				// WebGPU: the canvas already holds a 2d context, which it will hand back.
				if (backend === "auto") {
					this.#use2d(effect, canvas);
					return;
				}

				this.#out.error.set(new DOMException("canvas holds another kind of context", "InvalidStateError"));
				return;
			}

			console.debug("[video] rendering with WebGPU");
			await this.#useGpu(effect, context, device);
		});
	}

	#use2d(effect: Effect, canvas: Canvas): void {
		const ctx = canvas.getContext("2d") as CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D | null;
		if (!ctx) {
			this.#out.error.set(new DOMException("canvas holds another kind of context", "InvalidStateError"));
			return;
		}

		effect.set(this.#surface, new Canvas2D(ctx), undefined);
	}

	// Keep drawing through the shared `device`, switching to its replacement whenever it is lost,
	// until the run ends. Other renderers share the device, so only this canvas's surface is closed.
	async #useGpu(effect: Effect, context: GPUCanvasContext, device: GPUDevice): Promise<void> {
		let current = device;
		let surface: Gpu | undefined;

		effect.cleanup(() => {
			this.#surface.set(undefined);
			surface?.close();
		});

		for (;;) {
			surface = new Gpu(context, current);
			this.#surface.set(surface);

			const lost = await effect.race([current.lost]);
			if (!lost) return;

			this.#surface.set(undefined);
			surface.close();
			surface = undefined;
			console.warn(`[video] WebGPU device lost (${lost.reason}): ${lost.message}`);

			const next = await effect.race([probe()]);
			if (next === undefined || effect.abort.aborted) return;

			// The canvas already has a WebGPU context and never hands out a 2d one, so there is
			// nothing to fall back to on this canvas.
			if (typeof next === "string") {
				console.error(`[video] WebGPU device lost with no replacement: ${next}`);
				this.#out.error.set(
					new DOMException(`WebGPU device lost with no replacement: ${next}`, "InvalidStateError"),
				);
				return;
			}

			current = next;
		}
	}

	#runRender(effect: Effect, frame: VideoFrame | undefined): void {
		// Setting the size clears the canvas, even to the same value. Resize before drawing.
		const canvas = effect.get(this.in.canvas);
		const display = effect.get(this.in.display);
		if (canvas && display && (canvas.width !== display.width || canvas.height !== display.height)) {
			canvas.width = display.width;
			canvas.height = display.height;
		}
		const surface = effect.get(this.#surface);
		const presentation = effect.get(this.in.presentation);
		if (!surface) {
			this.#out.frame.update((current) => {
				current?.close();
				return undefined;
			});
			return;
		}

		const draw = () => {
			// WebGPU's normalized transform divides by the canvas dimensions. A detached or hidden
			// canvas can briefly be 0x0, so leave it clear and wait for the next size update. Check
			// when the draw runs because an animation callback may outlive the zero-sized canvas.
			if (canvas && (canvas.width === 0 || canvas.height === 0)) {
				this.#out.frame.update((current) => {
					current?.close();
					return undefined;
				});
				return;
			}
			try {
				surface.draw(frame, presentation);
				if (frame) canvasHealthy(canvas);
			} catch (error) {
				// A device can be lost between the surface check and draw. The surface effect will
				// replace it, while this frame is safely retried on the next signal.
				console.warn("video render failed", error);
				return;
			}

			this.#out.frame.update((current) => {
				current?.close();
				return frame?.clone();
			});
		};

		// Coalesce preview bursts on refresh. Playback is already paced and audio keeps
		// advancing when the browser throttles animation callbacks.
		if (this.#timing === "media") draw();
		else effect.animate(draw);
	}

	/** Stop drawing, close owned frames, and unconfigure the canvas, leaving the shared GPU device alive. */
	close(): void {
		this.#signals.close();
		this.#out.frame.update((current) => {
			current?.close();
			return undefined;
		});
	}
}
