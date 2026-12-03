import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import { Signal } from "@moq/signals";
import { Fanout } from "./fanout.ts";
import { Renderer } from "./preview.ts";
import type * as Encoder from "./video/index.ts";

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
		const fanout = new Fanout(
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
	it("keys the encoded preview on the publisher's effective interval", async () => {
		const keyFrames: (boolean | undefined)[] = [];
		const originals = ["VideoEncoder", "VideoDecoder"].map(
			(name) => [name, Object.getOwnPropertyDescriptor(globalThis, name)] as const,
		);
		Object.defineProperty(globalThis, "VideoEncoder", {
			configurable: true,
			value: class {
				state = "unconfigured";
				configure() {
					this.state = "configured";
				}
				encode(_frame: VideoFrame, options?: VideoEncoderEncodeOptions) {
					keyFrames.push(options?.keyFrame);
				}
				close() {
					this.state = "closed";
				}
			},
		});
		Object.defineProperty(globalThis, "VideoDecoder", {
			configurable: true,
			value: class {
				state = "unconfigured";
				configure() {
					this.state = "configured";
				}
				close() {
					this.state = "closed";
				}
			},
		});

		let push!: (frame: VideoFrame) => void;
		const fanout = new Fanout(
			new ReadableStream<VideoFrame>({
				start: (controller) => {
					push = (value) => controller.enqueue(value);
				},
			}),
			{ release: (frame) => frame.close() },
		);
		// A live raise to 60s while the catalog keeps declaring 1s: the publisher keys every 1s, not the 2s fallback.
		const encoder = {
			config: new Signal({ join: Duration.secs(60) }),
			in: { broadcast: new Signal({ out: { join: new Signal(Duration.secs(1)) } }) },
			out: {
				resolved: new Signal<VideoEncoderConfig>({
					codec: "vp8",
					width: 640,
					height: 360,
					bitrate: 1_000_000,
					bitrateMode: "constant",
				}),
			},
		} as unknown as Encoder.Encoder;

		const renderer = new Renderer({ frames: fanout, encoder, mode: "encoded" });
		try {
			await settle();
			for (const timestamp of [0, 500_000, 1_000_000]) {
				push({ timestamp, close() {} } as unknown as VideoFrame);
				await settle();
			}
			expect(keyFrames).toEqual([true, false, true]);
		} finally {
			renderer.close();
			fanout.close();
			for (const [name, original] of originals) {
				if (original) Object.defineProperty(globalThis, name, original);
				else Reflect.deleteProperty(globalThis, name);
			}
		}
	});
});
