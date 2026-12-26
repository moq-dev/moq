import { afterEach, beforeEach, expect, test } from "bun:test";
import { H264 } from "../video/probe.ts";
import { probe } from "./video.ts";

const encoder = Object.getOwnPropertyDescriptor(globalThis, "VideoEncoder");
const frame = Object.getOwnPropertyDescriptor(globalThis, "VideoFrame");
const userAgent = Object.getOwnPropertyDescriptor(navigator, "userAgent");

class Encoder {
	/** What each encoder was first configured with, before the probe retunes it. */
	static configs: VideoEncoderConfig[] = [];
	static async isConfigSupported(config: VideoEncoderConfig) {
		return {
			supported:
				config.bitrateMode !== "quantizer" &&
				(!config.codec.startsWith("av01") || config.hardwareAcceleration === "prefer-software"),
			config,
		};
	}

	#output: VideoEncoderInit["output"];
	#codec = "";
	#reorders = false;

	constructor(init: VideoEncoderInit) {
		this.#output = init.output;
	}

	configure(config: VideoEncoderConfig) {
		if (!this.#codec) Encoder.configs.push(config);
		this.#codec = config.codec;
		this.#reorders =
			config.hardwareAcceleration === "prefer-software" &&
			(config.codec === "avc1.640028" || config.codec === "avc1.4D401F");
	}

	encode() {}
	close() {}

	async flush() {
		// A two-byte HEVC NAL with a length prefix despite the Annex B request.
		const bytes = new Uint8Array([0, 0, 0, this.#codec.startsWith("hev1") ? 2 : 1, 0x26, 1]);
		const chunk = {
			timestamp: 0,
			byteLength: bytes.length,
			copyTo: (dest: Uint8Array) => dest.set(bytes),
		} as EncodedVideoChunk;
		this.#output(chunk, { decoderConfig: { codec: this.#codec } });
		if (this.#reorders) this.#output(chunk);
	}
}

beforeEach(() => {
	Encoder.configs = [];
	Object.defineProperty(globalThis, "VideoEncoder", { configurable: true, value: Encoder });
	Object.defineProperty(globalThis, "VideoFrame", {
		configurable: true,
		value: class {
			close() {}
		},
	});
});

afterEach(() => {
	if (encoder) Object.defineProperty(globalThis, "VideoEncoder", encoder);
	else Reflect.deleteProperty(globalThis, "VideoEncoder");
	if (frame) Object.defineProperty(globalThis, "VideoFrame", frame);
	else Reflect.deleteProperty(globalThis, "VideoFrame");
	if (userAgent) Object.defineProperty(navigator, "userAgent", userAgent);
	else Reflect.deleteProperty(navigator, "userAgent");
});

for (const version of [140, 142, 143, 152]) {
	test(`Firefox ${version} reports hardware support only when its probe is trustworthy`, async () => {
		Object.defineProperty(navigator, "userAgent", {
			configurable: true,
			value: `Mozilla/5.0 Firefox/${version}.0`,
		});
		expect(await probe("vp09.00.10.08")).toEqual({
			software: true,
			hardware: version < 143 ? undefined : true,
		});
	});
}

test("software-only AV1 is not advertised as usable encoding", async () => {
	expect(await probe("av01.0.08M.08")).toEqual({ software: false, hardware: false });
});

test("length-prefixed HEVC is refused and each preference is probed only once", async () => {
	const codec = "hev1.1.6.L93.B0";
	const unsupported = { software: false, hardware: false };
	expect(await Promise.all([probe(codec), probe(codec)])).toEqual([unsupported, unsupported]);
	expect(await probe(codec)).toEqual(unsupported);
	expect(Encoder.configs).toMatchObject([
		{ hardwareAcceleration: "prefer-software", hevc: { format: "annexb" } },
		{ hardwareAcceleration: "prefer-hardware", hevc: { format: "annexb" } },
	]);
});

test("H.264 falls through to Baseline only for the preference that reorders", async () => {
	expect(await probe(...H264)).toEqual({ software: true, hardware: true });
	expect(Encoder.configs.map(({ codec, hardwareAcceleration }) => [codec, hardwareAcceleration])).toEqual([
		["avc1.640028", "prefer-software"],
		["avc1.4D401F", "prefer-software"],
		["avc1.42E01E", "prefer-software"],
		["avc1.640028", "prefer-hardware"],
	]);
});
