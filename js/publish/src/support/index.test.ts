import { expect, mock, test } from "bun:test";
import { stubGlobals } from "@moq/common/test";

// Bun does not load Vite's worklet URL imports.
mock.module("../video/capture-worker.ts?worklet", () => ({ default: async () => "blob:fake-worker" }));

const { isSupported } = await import("./index.ts");

class NoOpus {
	static async isConfigSupported(config: AudioEncoderConfig) {
		return { supported: false, config };
	}
}

// The libav fallback leaves a native encoder in place, so it can't add the codecs that one lacks.
test.each([
	["both native codecs", { AudioEncoder: NoOpus, AudioDecoder: class {} }, "none"],
	["a native encoder alone", { AudioEncoder: NoOpus, AudioDecoder: undefined }, "none"],
	["a native decoder alone", { AudioEncoder: undefined, AudioDecoder: class {} }, "partial"],
	["neither native codec", { AudioEncoder: undefined, AudioDecoder: undefined }, "partial"],
] as const)("Opus encoding without native support: %s", async (_name, codecs, level) => {
	using _globals = stubGlobals({
		...codecs,
		HTMLVideoElement: class {},
		MediaStreamTrackProcessor: class {},
		VideoEncoder: undefined,
	});
	expect((await isSupported()).audio.encoding.opus).toBe(level);
});
