import { expect, mock, spyOn, test } from "bun:test";
import { join } from "node:path";
import { Duration } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import * as Container from "@moq/hang/container";
import { Time } from "@moq/net";
import { accepted as audio } from "./audio/supported.ts";
import { resolveContainer } from "./container.ts";
import { accepted as video } from "./video/supported.ts";
import { stubSupport } from "./webcodecs.test-util.ts";

// Valid catalog base64, but too short to contain even one MP4 box.
const broken = { kind: "cmaf", init: "AAAA" };

test("a catalog description cannot hide a malformed CMAF init from either probe", async () => {
	const supported = mock(() => true);
	using _ = stubSupport({ audio: supported, video: supported });
	using warnings = spyOn(console, "warn").mockImplementation(() => {});
	const aac = Catalog.AudioConfigSchema.parse({
		codec: "mp4a.40.2",
		sampleRate: 48_000,
		numberOfChannels: 2,
		description: "1190",
		container: broken,
	});
	const avc = Catalog.VideoConfigSchema.parse({
		codec: "avc1.640028",
		description: "01640028ffe100046764002801000268ee",
		container: broken,
	});

	expect(await Promise.all([audio(aac), video(avc)])).toEqual([undefined, undefined]);
	expect(supported).not.toHaveBeenCalled();
	expect(warnings).toHaveBeenCalledTimes(2);
	await expect(resolveContainer(aac, "audio")).rejects.toThrow();
	await expect(resolveContainer(avc, "video")).rejects.toThrow();
});

test("probe and decode use the catalog description in preference to the CMAF one", async () => {
	const { videoInit } = await Bun.file(new URL("../../hang/src/cmaf/fixtures.json", import.meta.url)).json();
	const probes: VideoDecoderConfig[] = [];
	using _ = stubSupport({
		video: (config) => {
			probes.push(config);
			return true;
		},
	});
	for (const description of [undefined, "01640028ffe100046764002801000268ee"]) {
		const config = Catalog.VideoConfigSchema.parse({
			codec: "avc1.64001f",
			container: { kind: "cmaf", init: videoInit },
			description,
		});
		const expected = Catalog.Hex.toBytes(description ?? "0164001fffe100046764001f01000268ee");
		expect(await video(config)).toBe(config.codec);
		expect(probes.at(-1)?.description).toEqual(expected);
		expect((await resolveContainer(config, "video"))?.description).toEqual(expected);
	}
});

test("cancelling while loading CMAF skips parsing the init", async () => {
	const abort = new AbortController();
	const config = Catalog.VideoConfigSchema.parse({ codec: "vp8", container: broken });
	const pending = resolveContainer(config, "video", abort.signal);
	abort.abort();
	expect(await pending).toBeUndefined();
});

test("each non-CMAF format reads its own timestamp and only audio derives packet duration", async () => {
	const payload = new Uint8Array([0xf8, 0xff, 0xfe]); // 20 ms Opus silence
	const timestamp = Time.Timestamp.fromMicros(100);
	for (const [kind, bytes, pts] of [
		["loc", Container.Loc.encode({ timestamp: 105, payload }), 105],
		["legacy", Container.Legacy.encodeFrame(payload, Duration.micros(105)), 105],
		["raw", payload, 100],
		["cts", new Uint8Array([5, ...payload]), 105],
	] as const) {
		const container = { kind };
		const opus = Catalog.AudioConfigSchema.parse({
			codec: "opus",
			sampleRate: 48_000,
			numberOfChannels: 2,
			container,
		});
		const vp8 = Catalog.VideoConfigSchema.parse({ codec: "vp8", container });
		const sound = (await resolveContainer(opus, "audio"))?.format.decode(bytes, timestamp)[0];
		const picture = (await resolveContainer(vp8, "video"))?.format.decode(bytes, timestamp)[0];
		expect(sound?.timestamp.asMicros()).toBe(pts);
		expect(picture?.timestamp.asMicros()).toBe(pts);
		expect(sound?.duration?.asMillis()).toBe(20);
		expect(picture?.duration).toBeUndefined();
	}
});

test("audio and video probes and decoders only import CMAF on demand", async () => {
	const { outputs } = await Bun.build({
		entrypoints: ["audio/supported", "video/supported", "audio/decoder", "video/decoder"].map((path) =>
			join(import.meta.dir, `${path}.ts`),
		),
		packages: "external",
		external: ["*?worklet"],
		splitting: true,
	});
	const transpiler = new Bun.Transpiler({ loader: "js" });
	const imports = new Set<string>();
	for (const output of outputs) {
		for (const { kind, path } of transpiler.scanImports(await output.text())) {
			if (path === "@moq/hang/cmaf") imports.add(kind);
		}
	}
	expect([...imports]).toEqual(["dynamic-import"]);
});
