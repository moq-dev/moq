import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import type * as Catalog from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { waitFor } from "../wait-for.test-util.ts";
import type { Decoder } from "./decoder.ts";
import { Renderer } from "./renderer.ts";

describe("Renderer", () => {
	let callbacks: Map<number, FrameRequestCallback>;
	let nextCallback: number;
	let originalRequest: PropertyDescriptor | undefined;
	let originalCancel: PropertyDescriptor | undefined;

	beforeEach(() => {
		callbacks = new Map();
		nextCallback = 0;
		originalRequest = Object.getOwnPropertyDescriptor(globalThis, "requestAnimationFrame");
		originalCancel = Object.getOwnPropertyDescriptor(globalThis, "cancelAnimationFrame");

		Object.defineProperty(globalThis, "requestAnimationFrame", {
			configurable: true,
			value: (callback: FrameRequestCallback) => {
				const id = ++nextCallback;
				callbacks.set(id, callback);
				return id;
			},
		});
		Object.defineProperty(globalThis, "cancelAnimationFrame", {
			configurable: true,
			value: (id: number) => callbacks.delete(id),
		});
	});

	afterEach(() => {
		if (originalRequest) Object.defineProperty(globalThis, "requestAnimationFrame", originalRequest);
		else Reflect.deleteProperty(globalThis, "requestAnimationFrame");

		if (originalCancel) Object.defineProperty(globalThis, "cancelAnimationFrame", originalCancel);
		else Reflect.deleteProperty(globalThis, "cancelAnimationFrame");
	});

	function paint(): number {
		const pending = [...callbacks.values()];
		callbacks.clear();
		for (const callback of pending) callback(0);
		return pending.length;
	}

	it("repaints the current frame when presentation metadata changes", async () => {
		const transforms: number[][] = [];
		const draws: unknown[][] = [];
		let context: CanvasRenderingContext2D;
		const canvas = {
			width: 640,
			height: 360,
			getContext: () => context,
		} as unknown as HTMLCanvasElement;

		context = {
			canvas,
			fillStyle: "",
			save: () => {},
			restore: () => {},
			fillRect: () => {},
			scale: () => {},
			translate: () => {},
			setTransform: (...matrix: number[]) => transforms.push(matrix),
			drawImage: (...args: unknown[]) => draws.push(args),
		} as unknown as CanvasRenderingContext2D;

		const frame = {
			timestamp: 1_000,
			codedHeight: 360,
			clone() {
				return this;
			},
			close() {},
		} as unknown as VideoFrame;
		const catalog = new Signal<Catalog.Video | undefined>({ renditions: {}, rotation: 0 });
		const decoder = {
			out: {
				display: new Signal({ width: 640, height: 360 }),
				frame: new Signal<VideoFrame | undefined>(frame),
				interlaced: new Signal(false),
			},
			source: { out: { catalog } },
		} as unknown as Decoder;
		const renderer = new Renderer({ decoder, canvas, visible: "never", backend: "2d" });

		try {
			await waitFor(
				() => callbacks.size,
				(value) => value > 0,
			);
			expect(paint()).toBe(1);
			expect(draws).toHaveLength(1);

			catalog.set({ renditions: {}, rotation: 90 });
			await waitFor(
				() => callbacks.size,
				(value) => value > 0,
			);

			expect(paint()).toBe(1);
			expect(draws).toHaveLength(2);
			expect(transforms.at(-1)).toEqual([0, 1, -1, 0, 640, 0]);
			expect(draws.at(-1)?.slice(1)).toEqual([0, 0, 360, 640]);

			// The rendition's interlacing rides the same presentation: the line above and below blend
			// in, offset by one source line along the rotated picture's height.
			(decoder.out.interlaced as Signal<boolean>).set(true);
			await waitFor(
				() => callbacks.size,
				(value) => value > 0,
			);

			expect(paint()).toBe(1);
			expect(draws.slice(2).map((draw) => draw.slice(1))).toEqual([
				[0, 0, 360, 640],
				[0, 640 / 360, 360, 640],
				[0, -640 / 360, 360, 640],
			]);
		} finally {
			renderer.close();
		}
	});

	it("gates an OffscreenCanvas on the tab's visibility alone", async () => {
		const listeners = new Set<() => void>();
		const page = {
			hidden: false,
			addEventListener: (_: string, fn: () => void) => listeners.add(fn),
			removeEventListener: (_: string, fn: () => void) => listeners.delete(fn),
		};
		// Drawing is beside the point here, so the canvas hands out no context.
		const globals = {
			document: page,
			OffscreenCanvas: class {
				getContext = () => null;
			},
		};
		const saved = Object.keys(globals).map(
			(key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const,
		);
		for (const [key, value] of Object.entries(globals)) {
			Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
		}

		// No IntersectionObserver exists here: an offscreen canvas must never ask for one.
		const canvas = new globals.OffscreenCanvas() as unknown as OffscreenCanvas;
		const decoder = {
			out: {
				display: new Signal(undefined),
				frame: new Signal<VideoFrame | undefined>(undefined),
				interlaced: new Signal(false),
			},
			source: { out: { catalog: new Signal(undefined) } },
		} as unknown as Decoder;
		const renderer = new Renderer({ decoder, canvas, visible: "20%", backend: "2d" });

		try {
			await waitFor(renderer.out.visible, (value) => value === true);
			expect(renderer.out.visible.peek()).toBe(true);

			page.hidden = true;
			for (const fn of listeners) fn();
			await waitFor(renderer.out.visible, (value) => value === false);
			expect(renderer.out.visible.peek()).toBe(false);
		} finally {
			renderer.close();
			for (const [key, descriptor] of saved) {
				if (descriptor) Object.defineProperty(globalThis, key, descriptor);
				else Reflect.deleteProperty(globalThis, key);
			}
		}
	});

	it("downloads into an OffscreenCanvas in a worker, which has no tab to hide", async () => {
		const saved = Object.getOwnPropertyDescriptor(globalThis, "OffscreenCanvas");
		const Offscreen = class {
			getContext = () => null;
		};
		Object.defineProperty(globalThis, "OffscreenCanvas", { configurable: true, writable: true, value: Offscreen });
		expect(typeof document).toBe("undefined");

		const decoder = {
			out: {
				display: new Signal(undefined),
				frame: new Signal<VideoFrame | undefined>(undefined),
				interlaced: new Signal(false),
			},
			source: { out: { catalog: new Signal(undefined) } },
		} as unknown as Decoder;
		const canvas = new Offscreen() as unknown as OffscreenCanvas;
		const renderer = new Renderer({ decoder, canvas, visible: "20%", backend: "2d" });
		try {
			await waitFor(renderer.out.visible, (value) => value === true);
			expect(renderer.out.visible.peek()).toBe(true);
		} finally {
			renderer.close();
			if (saved) Object.defineProperty(globalThis, "OffscreenCanvas", saved);
			else Reflect.deleteProperty(globalThis, "OffscreenCanvas");
		}
	});
});
