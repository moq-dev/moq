import { expect, test } from "bun:test";
import * as Catalog from "@moq/hang/catalog";
import { choose } from "./selection.ts";

/** A 720p camera at 220 kb/s beside its 240p, 360p and 480p rungs at `bitrates`. */
function camera(bitrates: [number, number, number]): Record<string, Catalog.VideoConfig> {
	const config = (height: number, bitrate: number): Catalog.VideoConfig => ({
		codec: "avc1.64001e",
		container: { kind: "legacy" },
		codedWidth: Catalog.u53(Math.floor((height * 16) / 9)),
		codedHeight: Catalog.u53(height),
		bitrate: Catalog.u53(bitrate),
	});
	return {
		"720p": config(720, 220_000),
		"480p": config(480, bitrates[2]),
		"360p": config(360, bitrates[1]),
		"240p": config(240, bitrates[0]),
	};
}

// What `moq-transcode` derives, and what it would without holding the rungs below the source.
const capped = camera([59_323, 123_046, 196_608]);
const configured = camera([684_000, 1_400_000, 2_200_000]);
const pick = (renditions: Record<string, Catalog.VideoConfig>, rate: number, pixels?: number) =>
	choose({ renditions }, renditions, { pixels }, rate, new Map());

test("a cheap source outranks its capped rungs", () => {
	expect(pick(capped, 10_000_000)).toBe("720p");
	expect(pick(capped, 275_000)).toBe("720p");
	expect(pick(capped, 274_000)).toBe("480p");
	expect(pick(capped, 100_000)).toBe("240p");
});

test("a grid tile takes a capped rung the link affords", () => {
	const tile = 640 * 360;
	expect(pick(capped, 500_000, tile)).toBe("360p");
	// Rungs as configured leave the tile one that costs more than the link carries.
	expect(pick(configured, 500_000, tile)).toBe("240p");
	expect(Number(configured["240p"].bitrate)).toBeGreaterThan(500_000);
});
