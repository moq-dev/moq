import { describe, expect, it } from "bun:test";
import { Duration, yieldNow } from "@moq/clock";
import type * as Catalog from "@moq/hang/catalog";
import { Signal } from "@moq/signals";
import { waitFor } from "../wait-for.test-util.ts";
import { stubGlobals } from "../webcodecs.test-util.ts";
import type { Decoder } from "./decoder.ts";
import { Renderer } from "./renderer.ts";

describe("Renderer", () => {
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
			in: { enabled: new Signal(false) },
			lead: new Signal(Duration.ZERO),
			out: {
				display: new Signal({ width: 640, height: 360 }),
				frame: new Signal<VideoFrame | undefined>(frame),
				interlaced: new Signal(false),
			},
			still: new Signal(false),
			source: { out: { catalog } },
		} as unknown as Decoder;
		const renderer = new Renderer({ decoder, canvas, visible: "never", backend: "2d" });

		try {
			await yieldNow();
			expect(draws).toHaveLength(1);

			catalog.set({ renditions: {}, rotation: 90 });
			await yieldNow();
			expect(draws).toHaveLength(2);
			expect(transforms.at(-1)).toEqual([0, 1, -1, 0, 640, 0]);
			expect(draws.at(-1)?.slice(1)).toEqual([0, 0, 360, 640]);

			// The rendition's interlacing rides the same presentation: the line above and below blend
			// in, offset by one source line along the rotated picture's height.
			(decoder.out.interlaced as Signal<boolean>).set(true);
			await yieldNow();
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
			in: { enabled: new Signal(false) },
			lead: new Signal(Duration.ZERO),
			out: {
				display: new Signal(undefined),
				frame: new Signal<VideoFrame | undefined>(undefined),
				interlaced: new Signal(false),
			},
			still: new Signal(false),
			source: { out: { catalog: new Signal(undefined) } },
		} as unknown as Decoder;
		const renderer = new Renderer({ decoder, canvas, visible: "20%", backend: "2d" });

		try {
			await waitFor(renderer.out.visible, (value) => value === true);
			expect(renderer.out.visible.peek()).toBe(true);
			expect(renderer.hidden.peek()).toBeUndefined();

			page.hidden = true;
			for (const fn of listeners) fn();
			await waitFor(renderer.out.visible, (value) => value === false);
			expect(renderer.out.visible.peek()).toBe(false);
			expect(renderer.hidden.peek()).toBe("tab");
		} finally {
			renderer.close();
			for (const [key, descriptor] of saved) {
				if (descriptor) Object.defineProperty(globalThis, key, descriptor);
				else Reflect.deleteProperty(globalThis, key);
			}
		}
	});

	it("names why video is held back, but not a canvas it has yet to measure or a caller's choice", async () => {
		const page = Object.assign(new EventTarget(), { hidden: false });
		let report: (intersecting: boolean) => void = () => {};
		using _globals = stubGlobals({
			document: page,
			IntersectionObserver: class {
				constructor(callback: (entries: { isIntersecting: boolean }[]) => void) {
					report = (isIntersecting) => callback([{ isIntersecting }]);
				}
				observe() {}
				disconnect() {}
			},
		});
		const decoder = {
			in: { enabled: new Signal(false) },
			lead: new Signal(Duration.ZERO),
			out: {
				display: new Signal(undefined),
				frame: new Signal<VideoFrame | undefined>(undefined),
				interlaced: new Signal(false),
			},
			still: new Signal(false),
			source: { out: { catalog: new Signal(undefined) } },
		} as unknown as Decoder;
		const visible = new Signal("20%");
		const canvas = { getContext: () => null } as unknown as HTMLCanvasElement;
		const renderer = new Renderer({ decoder, canvas, visible, backend: "2d" });
		const held = () => ({ visible: renderer.out.visible.peek(), hidden: renderer.hidden.peek() });
		try {
			await yieldNow();
			expect(held()).toEqual({ visible: false, hidden: undefined });
			report(false);
			expect(held()).toEqual({ visible: false, hidden: "offscreen" });
			report(true);
			expect(held()).toEqual({ visible: true, hidden: undefined });
			page.hidden = true;
			page.dispatchEvent(new Event("visibilitychange"));
			expect(held()).toEqual({ visible: false, hidden: "tab" });
			visible.set("never");
			await yieldNow();
			expect(held()).toEqual({ visible: false, hidden: undefined });
		} finally {
			renderer.close();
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
			in: { enabled: new Signal(false) },
			lead: new Signal(Duration.ZERO),
			out: {
				display: new Signal(undefined),
				frame: new Signal<VideoFrame | undefined>(undefined),
				interlaced: new Signal(false),
			},
			still: new Signal(false),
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
