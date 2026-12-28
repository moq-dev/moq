import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { Distributor } from "@moq/browser/video";
import { yieldNow } from "@moq/clock";
import { Renderer } from "./preview.ts";

async function settle(): Promise<void> {
	for (let i = 0; i < 5; i++) await yieldNow();
}

describe("Preview.Renderer", () => {
	let callbacks: FrameRequestCallback[];
	let originalRequest: PropertyDescriptor | undefined;
	let originalCancel: PropertyDescriptor | undefined;

	beforeEach(() => {
		callbacks = [];
		originalRequest = Object.getOwnPropertyDescriptor(globalThis, "requestAnimationFrame");
		originalCancel = Object.getOwnPropertyDescriptor(globalThis, "cancelAnimationFrame");
		Object.defineProperty(globalThis, "requestAnimationFrame", {
			configurable: true,
			value: (callback: FrameRequestCallback) => callbacks.push(callback),
		});
		Object.defineProperty(globalThis, "cancelAnimationFrame", {
			configurable: true,
			value: (id: number) => {
				callbacks[id - 1] = () => {};
			},
		});
	});

	afterEach(() => {
		if (originalRequest) Object.defineProperty(globalThis, "requestAnimationFrame", originalRequest);
		else Reflect.deleteProperty(globalThis, "requestAnimationFrame");
		if (originalCancel) Object.defineProperty(globalThis, "cancelAnimationFrame", originalCancel);
		else Reflect.deleteProperty(globalThis, "cancelAnimationFrame");
	});

	it("draws the captured frame rotated and mirrored at its presented size", async () => {
		const transforms: number[][] = [];
		const draws: unknown[][] = [];
		const canvas = { width: 300, height: 150 } as HTMLCanvasElement;
		Object.assign(canvas, {
			getContext: () => ({
				canvas,
				fillStyle: "",
				save: () => {},
				restore: () => {},
				fillRect: () => {},
				setTransform: (...matrix: number[]) => transforms.push(matrix),
				drawImage: (...args: unknown[]) => draws.push(args),
			}),
		});

		const frame = {
			timestamp: 0,
			displayWidth: 640,
			displayHeight: 360,
			clone() {
				return this;
			},
			close() {},
		} as unknown as VideoFrame;

		let push!: (frame: VideoFrame) => void;
		const fanout = new Distributor(
			new ReadableStream<VideoFrame>({
				start: (controller) => {
					push = (value) => controller.enqueue(value);
				},
			}),
		);

		const renderer = new Renderer({ canvas, frames: fanout, flip: true, rotation: 90, backend: "2d" });
		try {
			push(frame);
			await settle();
			for (const callback of callbacks.splice(0)) callback(0);

			expect(canvas.width).toBe(360);
			expect(canvas.height).toBe(640);
			expect(transforms.at(-1)).toEqual([0, 1, 1, 0, 0, 0]);
			expect(draws.at(-1)?.slice(1)).toEqual([0, 0, 640, 360]);
		} finally {
			renderer.close();
			fanout.close();
		}
	});

	it("never hands the renderer a frame it already replaced", async () => {
		const draws: unknown[] = [];
		const canvas = { width: 300, height: 150 } as HTMLCanvasElement;
		Object.assign(canvas, {
			getContext: () => ({
				canvas,
				fillStyle: "",
				save: () => {},
				restore: () => {},
				fillRect: () => {},
				setTransform: () => {},
				drawImage: (image: unknown) => draws.push(image),
			}),
		});

		// A frame whose clones share its lifetime, like a real VideoFrame: cloning a closed one throws.
		const stale: number[] = [];
		const capture = (id: number) => {
			let open = true;
			const frame = {
				id,
				timestamp: id,
				displayWidth: 640,
				displayHeight: 360,
				clone() {
					if (!open) {
						stale.push(id);
						throw new DOMException("closed", "InvalidStateError");
					}
					return { ...frame, close() {} };
				},
				close() {
					open = false;
				},
			};
			return frame as unknown as VideoFrame;
		};

		let push!: (frame: VideoFrame) => void;
		const fanout = new Distributor(
			new ReadableStream<VideoFrame>({
				start: (controller) => {
					push = (value) => controller.enqueue(value);
				},
			}),
		);

		const errors: unknown[] = [];
		const originalError = console.error;
		console.error = (...args: unknown[]) => errors.push(args);
		const renderer = new Renderer({ canvas, frames: fanout, backend: "2d" });
		try {
			// Sweep the gap between captures so one lands while the renderer has a draw queued.
			for (let id = 0; id < 20; id++) {
				push(capture(id));
				for (let tick = 0; tick < id % 10; tick++) await Promise.resolve();
			}
			await settle();
			for (const callback of callbacks.splice(0)) callback(0);

			expect(stale).toEqual([]);
			expect(errors).toEqual([]);
			expect((draws.at(-1) as { id: number } | undefined)?.id).toBe(19);
		} finally {
			console.error = originalError;
			renderer.close();
			fanout.close();
		}
	});
});
