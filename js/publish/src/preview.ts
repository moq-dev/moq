import { Effect, type Getter, getter, type Inputs, type Readonlys, Signal } from "@moq/signals";
import * as Video from "@moq/video";
import type { Fanout } from "./fanout.ts";
import { Transcode } from "./preview-transcode.ts";
import { keyframeInterval } from "./video/encoder.ts";
import type * as Encoder from "./video/index.ts";

export type { Backend, Canvas } from "@moq/video";

/**
 * What the canvas preview renders.
 * - `none`: nothing, an easy way to toggle the preview off without removing the element.
 * - `source`: the raw captured frames, drawn directly (cheap, no extra codec work).
 * - `encoded`: a decoded copy of the encoded video, so the preview shows the same codec
 *   artifacts a viewer would receive. This costs a full extra encode + decode pass.
 */
export type Mode = "none" | "source" | "encoded";

/** Signals the preview reads. */
export type RendererInput = {
	// The canvas to draw into, on the main thread or in a worker. Undefined renders nothing.
	canvas: Getter<Video.Canvas | undefined>;
	// The captured frames to draw. We subscribe for our own copies and close them.
	frames: Getter<Fanout<VideoFrame> | undefined>;
	// The display size, for sizing the canvas before the first frame.
	display: Getter<{ width: number; height: number } | undefined>;
	// Whether to mirror the video horizontally.
	flip: Getter<boolean>;
	// Clockwise rotation needed to display the video upright.
	rotation: Getter<number>;
	// The encoder to re-encode through in `encoded` mode. Falls back to the raw frame when unset.
	encoder: Getter<Encoder.Encoder | undefined>;
	// What to render. Defaults to `source`.
	mode: Getter<Mode>;
	// Whether to render at all. Defaults to true.
	enabled: Getter<boolean>;
	// Which graphics API draws the preview. See {@link Video.Backend}. Defaults to "auto".
	backend: Getter<Video.Backend>;
};

/** Constructor options for the canvas preview: the frame source plus the encoder to mirror in `encoded` mode. */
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

	// Whether we've already warned about `encoded` mode without an encoder, so it fires at most once.
	#warnedNoEncoder = false;

	// The newest frame to draw, owned here and closed when replaced: a preview draws one frame per
	// paint, so anything older is thrown away rather than queued. The renderer reads it directly, as
	// anything derived from it updates a microtask late and could still hold a frame closed here.
	#latest = new Signal<VideoFrame | undefined>(undefined);

	#signals = new Effect();

	constructor(props?: RendererProps) {
		this.in = {
			canvas: getter(props?.canvas),
			frames: getter(props?.frames),
			display: getter(props?.display),
			flip: getter(props?.flip ?? false),
			rotation: getter(props?.rotation ?? 0),
			encoder: getter(props?.encoder),
			mode: getter(props?.mode ?? "source"),
			enabled: getter(props?.enabled ?? true),
			backend: getter(props?.backend ?? "auto"),
		};

		this.#signals.run(this.#runSelect.bind(this));

		const video = new Video.Renderer({
			canvas: this.in.canvas,
			frame: this.#latest,
			// Size the canvas to the frame we're drawing so `encoded` mode shows the true transmitted
			// resolution (which can be smaller than the capture). Fall back to the capture dimensions
			// until the first frame arrives.
			display: this.#signals.computed((effect) => {
				const current = effect.get(this.#latest);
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

	// Pick the frame source based on the mode, spinning up a transcoder for `encoded`.
	#runSelect(effect: Effect): void {
		effect.cleanup(() => this.#show(undefined));

		const mode = effect.get(this.in.mode);
		if (mode === "none" || !effect.get(this.in.enabled)) return;

		if (mode === "encoded") {
			const encoder = effect.get(this.in.encoder);
			if (encoder) {
				const transcode = new Transcode({
					source: this.in.frames,
					config: encoder.out.resolved,
					interval: effect.computed((effect) => {
						const broadcast = effect.get(encoder.in.broadcast);
						const declared = broadcast ? effect.get(broadcast.out.join) : undefined;
						return keyframeInterval(effect.get(encoder.config)?.join, declared);
					}),
				});
				effect.cleanup(() => transcode.close());

				// Clone the transcoder's frame as soon as it changes: it is open whenever read, since
				// the transcoder closes a frame only as it replaces it.
				effect.run((forward) => {
					this.#show(forward.get(transcode.out.frame)?.clone());
				});
				return;
			}

			// No encoder to mirror: fall back to the raw frame rather than rendering nothing.
			if (!this.#warnedNoEncoder) {
				this.#warnedNoEncoder = true;
				console.warn('moq-publish: preview="encoded" requires an encoder; showing the raw source.');
			}
		}

		this.#pump(effect);
	}

	// Draw `frame` next, taking ownership of it and closing the one it replaces.
	#show(frame: VideoFrame | undefined): void {
		this.#latest.update((prev) => {
			prev?.close();
			return frame;
		});
	}

	// Keep only the newest captured frame. A queue of 1 means a busy main thread drops frames at the
	// fanout instead of drawing a backlog of stale ones.
	#pump(effect: Effect): void {
		const fanout = effect.get(this.in.frames);
		if (!fanout) return;

		const reader = fanout.subscribe(effect, 1).getReader();
		effect.cleanup(() => {
			reader.cancel().catch(() => {});
		});

		// Not raced against teardown, which would drop a frame whose read had already resolved.
		effect.spawn(async () => {
			for (;;) {
				const { value: frame } = await reader.read();
				if (!frame) break;

				// The select cleanup already released the latest frame, so keep nothing past it.
				if (effect.abort.aborted) {
					frame.close();
					break;
				}

				this.#show(frame);
			}
		});
	}

	/** Stop and release everything this holds. */
	close(): void {
		this.#signals.close();
	}
}
