import * as Video from "@moq/browser/video";
import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";

export type { Backend, Canvas } from "@moq/browser/video";

/** Show the captured frames (`source`) or turn off the preview (`none`). */
export type Mode = "none" | "source";

/** Signals the preview reads. */
export type RendererInput = {
	/** The canvas to draw into, on the main thread or in a worker. Undefined renders nothing. */
	canvas: Getter<Video.Canvas | undefined>;
	/** The captured frames to draw. The preview subscribes for its own copies and closes them. */
	frames: Getter<Video.Fanout<VideoFrame> | undefined>;
	/** The display size, for sizing the canvas before the first frame. */
	display: Getter<
		| {
				/** The width in pixels. */
				width: number;
				/** The height in pixels. */
				height: number;
		  }
		| undefined
	>;
	/** Whether to mirror the video horizontally. */
	flip: Getter<boolean>;
	/** Clockwise rotation needed to display the video upright. */
	rotation: Getter<number>;
	/** What to render. Defaults to `source`. */
	mode: Getter<Mode>;
	/** Whether to render at all. Defaults to true. */
	enabled: Getter<boolean>;
	/** Which graphics API draws the preview. See {@link Video.Backend}. Defaults to "auto". */
	backend: Getter<Video.Backend>;
};

/** Constructor options for the canvas preview. */
export type RendererProps = Inputs<RendererInput>;

/** Signals the preview derives. */
export type RendererOutput = {
	/**
	 * Why drawing stopped, or undefined while healthy. Branch on its `name`:
	 *
	 * - `"NotSupportedError"`: `"webgpu"` was requested where WebGPU cannot render a `VideoFrame`.
	 * - `"InvalidStateError"`: the canvas cannot be drawn to anymore, because the GPU went away with
	 *   no replacement or the canvas already holds another kind of context. Pass a fresh canvas to recover.
	 */
	error: Getter<Error | undefined>;
};

/** Renders a `<canvas>` preview of the locally published video. */
export class Renderer {
	/** The wired inputs, read-only. */
	readonly in: Readonlys<RendererInput>;

	/** The derived outputs, read-only. */
	readonly out: Readonlys<RendererOutput>;

	#signals = new Effect();

	constructor(props?: RendererProps) {
		this.in = {
			canvas: getter(props?.canvas),
			frames: getter(props?.frames),
			display: getter(props?.display),
			flip: getter(props?.flip ?? false),
			rotation: getter(props?.rotation ?? 0),
			mode: getter(props?.mode ?? "source"),
			enabled: getter(props?.enabled ?? true),
			backend: getter(props?.backend ?? "auto"),
		};

		// Draw directly from the signal that owns the frame. A computed copy can lag a
		// microtask behind and still point to a frame that holdLatest has already closed.
		const latest = new Signal<VideoFrame | undefined>(undefined);
		this.#signals.run((effect) => {
			if (effect.get(this.in.mode) !== "source" || !effect.get(this.in.enabled)) return;
			const frames = effect.get(this.in.frames);
			if (frames) Video.holdLatest(effect, frames, latest);
		});

		const video = new Video.Renderer({
			canvas: this.in.canvas,
			frame: latest,
			display: this.#signals.computed((effect) => {
				const current = effect.get(latest);
				const display = current
					? { width: current.displayWidth, height: current.displayHeight }
					: effect.get(this.in.display);
				return display ? Video.rotateDimensions(display, effect.get(this.in.rotation)) : undefined;
			}),
			presentation: this.#signals.computed((effect) => ({
				flip: effect.get(this.in.flip),
				rotation: effect.get(this.in.rotation),
			})),
			backend: this.in.backend,
		});
		this.#signals.cleanup(() => video.close());

		this.out = { error: video.out.error };
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
