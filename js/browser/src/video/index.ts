/**
 * Draw video frames into a canvas.
 *
 * {@link Renderer} paints `VideoFrame`s through WebGPU, importing each one as an external texture
 * in its own colour space, and through Canvas2D where WebGPU cannot. `@moq/watch` and the
 * `@moq/publish` preview both render through it.
 *
 * ```ts
 * import * as Video from "@moq/browser/video";
 *
 * const canvas = new Signal(document.querySelector("canvas") ?? undefined);
 * const renderer = new Video.Renderer({ canvas, frame, presentation: { rotation: 90 } });
 *
 * // A canvas that lost its GPU never hands out another context, so swap in a fresh one.
 * renderer.out.error.subscribe((error) => {
 * 	const old = canvas.peek();
 * 	if (error?.name !== "InvalidStateError" || !old) return;
 * 	const fresh = old.cloneNode() as HTMLCanvasElement;
 * 	old.replaceWith(fresh);
 * 	canvas.set(fresh);
 * });
 * ```
 *
 * @module
 */

export { Distributor, type Fanout } from "./fanout.ts";
export { holdLatest, latestFrame } from "./latest.ts";
export {
	canvasPresentationTransform,
	type Dimensions,
	type Presentation,
	rotateDimensions,
} from "./presentation.ts";
export * from "./renderer.ts";
