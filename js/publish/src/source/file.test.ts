import { expect, mock, spyOn, test } from "bun:test";
import { Duration } from "@moq/clock";
import { Manual } from "@moq/clock/test";
import { Signal } from "@moq/signals";
import * as Mediabunny from "mediabunny";
import { File as FileSource, media } from "./file.ts";

const flush = () => new Promise<void>((resolve) => queueMicrotask(resolve));

async function settle(times = 5): Promise<void> {
	for (let i = 0; i < times; i++) await flush();
}

test("the file picker opens before yielding to media loading", () => {
	const document = Object.getOwnPropertyDescriptor(globalThis, "document");
	const click = mock(() => {});
	const input = { type: "", accept: "", addEventListener: mock(() => {}), click };
	Object.defineProperty(globalThis, "document", {
		configurable: true,
		value: { createElement: () => input },
	});
	const source = new FileSource();
	try {
		source.prompt();
		expect(click).toHaveBeenCalledTimes(1);
	} finally {
		source.close();
		if (document) Object.defineProperty(globalThis, "document", document);
		else Reflect.deleteProperty(globalThis, "document");
	}
});

test.each(["close", "clear", "disable"])("%s during media import does not start reading the file", async (action) => {
	const started = Promise.withResolvers<void>();
	const pending = Promise.withResolvers<typeof Mediabunny>();
	using _load = spyOn(media, "load").mockImplementation(() => {
		started.resolve();
		return pending.promise;
	});
	using canRead = spyOn(Mediabunny.Input.prototype, "canRead").mockResolvedValue(false);
	const enabled = new Signal(true);
	const source = new FileSource({
		file: new File([new Uint8Array([0])], "video.mp4", { type: "video/mp4" }),
		enabled,
	});
	try {
		await started.promise;
		const stopped = source.out.state.changed();
		if (action === "close") source.close();
		else if (action === "clear") source.file.set(undefined);
		else enabled.set(false);
		expect(await stopped).toEqual({ kind: "off" });

		// The decoder registered its continuation first, so it runs before our assertions.
		pending.resolve(Mediabunny);
		await pending.promise;
		expect(canRead).not.toHaveBeenCalled();
		expect(source.out.source.peek()).toBeUndefined();
	} finally {
		source.close();
		pending.resolve(Mediabunny);
	}
});

test("exposes a decode error until the file is cleared", async () => {
	const source = new FileSource({ file: new File(["invalid"], "broken.mp4") });
	try {
		let state = source.out.state.peek();
		while (state.kind !== "ended") state = await source.out.state.changed();
		expect(state).toMatchObject({ kind: "ended", reason: "error" });
		source.file.set(undefined);
		await settle();
		expect(source.out.state.peek()).toEqual({ kind: "off" });
	} finally {
		source.close();
	}
});

test("clearing a decoded file clears its published media", async () => {
	const createImageBitmap = Object.getOwnPropertyDescriptor(globalThis, "createImageBitmap");
	const videoFrame = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");

	Object.defineProperty(globalThis, "createImageBitmap", {
		configurable: true,
		value: async () => ({ close() {} }),
	});
	Object.defineProperty(globalThis, "VideoFrame", {
		configurable: true,
		value: class {
			close() {}
		},
	});

	const source = new FileSource({
		file: new File([new Uint8Array([0])], "still.png", { type: "image/png" }),
	});

	try {
		await settle();
		expect(source.out.source.peek()?.video).toBeDefined();

		source.file.set(undefined);
		await settle();
		expect(source.out.source.peek()).toBeUndefined();
	} finally {
		source.close();
		if (createImageBitmap) Object.defineProperty(globalThis, "createImageBitmap", createImageBitmap);
		else Reflect.deleteProperty(globalThis, "createImageBitmap");
		if (videoFrame) Object.defineProperty(globalThis, "VideoFrame", videoFrame);
		else Reflect.deleteProperty(globalThis, "VideoFrame");
	}
});

test.each(["clear", "disable"])("%s releases a late image bitmap immediately", async (action) => {
	const createImageBitmap = Object.getOwnPropertyDescriptor(globalThis, "createImageBitmap");
	const bitmap = { close: mock(() => {}) };
	const started = Promise.withResolvers<void>();
	const pending = Promise.withResolvers<typeof bitmap>();
	Object.defineProperty(globalThis, "createImageBitmap", {
		configurable: true,
		value: () => {
			started.resolve();
			return pending.promise;
		},
	});

	const enabled = new Signal(true);
	const source = new FileSource({
		file: new File([new Uint8Array([0])], "still.png", { type: "image/png" }),
		enabled,
	});
	try {
		await started.promise;
		const stopped = source.out.state.changed();
		if (action === "clear") source.file.set(undefined);
		else enabled.set(false);
		expect(await stopped).toEqual({ kind: "off" });

		pending.resolve(bitmap);
		await pending.promise;
		expect(bitmap.close).toHaveBeenCalledTimes(1);
		expect(source.out.source.peek()).toBeUndefined();
	} finally {
		source.close();
		if (createImageBitmap) Object.defineProperty(globalThis, "createImageBitmap", createImageBitmap);
		else Reflect.deleteProperty(globalThis, "createImageBitmap");
	}
});

test("an image is one frame, stamped now, and ends on teardown", async () => {
	const createImageBitmap = Object.getOwnPropertyDescriptor(globalThis, "createImageBitmap");
	const videoFrame = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");

	Object.defineProperty(globalThis, "createImageBitmap", {
		configurable: true,
		value: async () => ({ close() {} }),
	});
	Object.defineProperty(globalThis, "VideoFrame", {
		configurable: true,
		value: class {
			timestamp: number;
			constructor(_image: unknown, init: { timestamp: number }) {
				this.timestamp = init.timestamp;
			}
			close() {}
		},
	});

	const clock = new Manual();
	const installed = clock.install();
	// Start away from zero so an unanchored timestamp can't pass by accident.
	clock.jump(Duration.secs(1));

	const source = new FileSource({
		file: new File([new Uint8Array([0])], "still.png", { type: "image/png" }),
	});

	try {
		await settle();
		const video = source.out.source.peek()?.video;
		if (!video || !("frames" in video)) throw new Error("missing image frames");
		const reader = video.frames.getReader();
		expect((await reader.read()).value?.timestamp).toBe(1_000_000);

		// The capture repeats a still picture itself, so the source sends nothing more.
		let done: boolean | undefined;
		const next = reader.read().then((result) => {
			done = result.done;
		});
		clock.jump(Duration.secs(60));
		await settle();
		expect(done).toBeUndefined();

		source.close();
		await next;
		expect(done).toBe(true);
	} finally {
		source.close();
		installed.close();
		if (createImageBitmap) Object.defineProperty(globalThis, "createImageBitmap", createImageBitmap);
		else Reflect.deleteProperty(globalThis, "createImageBitmap");
		if (videoFrame) Object.defineProperty(globalThis, "VideoFrame", videoFrame);
		else Reflect.deleteProperty(globalThis, "VideoFrame");
	}
});
