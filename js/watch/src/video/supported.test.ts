import { expect, test } from "bun:test";
import * as Catalog from "@moq/hang/catalog";
import { stubSupport } from "../webcodecs.test-util.ts";
import { displayAspect } from "./config.ts";
import { accepted } from "./supported.ts";

function config(fields: Record<string, unknown>): Catalog.VideoConfig {
	return Catalog.VideoConfigSchema.parse({
		codec: "avc1.640028",
		container: { kind: "legacy" },
		...fields,
	});
}

// Like WebCodecs, which throws a TypeError when only one display aspect dimension is set.
function strict(probe: VideoDecoderConfig): boolean {
	if ((probe.displayAspectWidth === undefined) !== (probe.displayAspectHeight === undefined)) {
		throw new TypeError("displayAspectWidth and displayAspectHeight must both be set");
	}
	return true;
}

test("a lone display aspect dimension is ignored rather than failing the probe", async () => {
	const probes: VideoDecoderConfig[] = [];
	using _ = stubSupport({
		video: (probe) => {
			probes.push(probe);
			return strict(probe);
		},
	});

	expect(await accepted(config({ displayAspectWidth: 16 }))).toBe("avc1.640028");
	expect(await accepted(config({ displayAspectHeight: 9 }))).toBe("avc1.640028");
	expect(await accepted(config({ displayAspectWidth: 16, displayAspectHeight: 9 }))).toBe("avc1.640028");

	expect(
		probes.map(({ displayAspectWidth, displayAspectHeight }) => [displayAspectWidth, displayAspectHeight]),
	).toEqual([
		[undefined, undefined],
		[undefined, undefined],
		[16, 9],
	]);
});

test("displayAspect forwards the pair or neither", () => {
	expect(displayAspect({})).toEqual({});
	expect(displayAspect({ displayAspectWidth: 16 })).toEqual({});
	expect(displayAspect({ displayAspectHeight: 9 })).toEqual({});
	expect(displayAspect({ displayAspectWidth: 16, displayAspectHeight: 9 })).toEqual({
		displayAspectWidth: 16,
		displayAspectHeight: 9,
	});
});
