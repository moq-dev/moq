import { expect, test } from "bun:test";
import { stubGlobals } from "@moq/common/test";
import { isSupported } from "./index.ts";

test("playback probes the rendering path and trusts Firefox hardware probes from 143", async () => {
	const original = new Map<object, Map<string, PropertyDescriptor | undefined>>();
	function stub(target: object, key: string, value: unknown) {
		const fields = original.get(target) ?? new Map<string, PropertyDescriptor | undefined>();
		if (!fields.has(key)) fields.set(key, Object.getOwnPropertyDescriptor(target, key));
		original.set(target, fields);
		Object.defineProperty(target, key, { configurable: true, value });
	}
	try {
		stub(globalThis, "AudioContext", class {});
		stub(globalThis, "AudioWorkletNode", undefined);
		stub(globalThis, "HTMLCanvasElement", class {});
		stub(globalThis, "document", { createElement: () => ({ getContext: () => null }) });
		stub(globalThis, "VideoDecoder", {
			isConfigSupported: async (config: VideoDecoderConfig) => ({ supported: true, config }),
		});
		stub(navigator, "userAgent", "Firefox/142");
		const before = await isSupported();
		expect(before.audio.render).toBe(false);
		expect(before.video.render).toBe(false);
		expect(before.video.decoding?.vp9.hardware).toBeUndefined();

		stub(globalThis, "AudioWorkletNode", class {});
		stub(globalThis, "document", { createElement: () => ({ getContext: () => ({}) }) });
		stub(navigator, "userAgent", "Firefox/143");
		const after = await isSupported();
		expect(after.audio.render).toBe(true);
		expect(after.video.render).toBe(true);
		expect(after.video.decoding?.vp9.hardware).toBe(true);
	} finally {
		for (const [target, fields] of original) {
			for (const [key, descriptor] of fields) {
				if (descriptor) Object.defineProperty(target, key, descriptor);
				else Reflect.deleteProperty(target, key);
			}
		}
	}
});

class NoOpus {
	static async isConfigSupported(config: AudioDecoderConfig) {
		return { supported: false, config };
	}
}

// The libav fallback leaves a native decoder in place, so it can't add the codecs that one lacks.
test.each([
	["both native codecs", { AudioDecoder: NoOpus, AudioEncoder: class {} }, "none"],
	["a native decoder alone", { AudioDecoder: NoOpus, AudioEncoder: undefined }, "none"],
	["a native encoder alone", { AudioDecoder: undefined, AudioEncoder: class {} }, "partial"],
	["neither native codec", { AudioDecoder: undefined, AudioEncoder: undefined }, "partial"],
] as const)("Opus decoding without native support: %s", async (_name, codecs, level) => {
	using _globals = stubGlobals({ ...codecs, VideoDecoder: undefined, HTMLCanvasElement: undefined });
	expect((await isSupported()).audio.decoding.opus).toBe(level);
});
