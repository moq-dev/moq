import { expect, test } from "bun:test";
import { yieldNow } from "@moq/clock";
import * as Catalog from "@moq/hang/catalog";
import { Effect, Signal } from "@moq/signals";
import { waitFor } from "../wait-for.test-util.ts";
import { playbackIdentity } from "./config.ts";

function config(fields: Record<string, unknown> = {}): Catalog.VideoConfig {
	return Catalog.VideoConfigSchema.parse({
		codec: "avc1.64001f",
		container: { kind: "legacy" },
		description: "0142002a",
		optimizeForLatency: true,
		...fields,
	});
}

test("metadata changes do not change the playback identity", async () => {
	const rendition = new Signal<Catalog.VideoConfig>(config());
	const root = new Effect();
	const identity = root.computed((effect) => playbackIdentity(effect.get(rendition)));
	let runs = 0;

	root.run((effect) => {
		effect.get(identity);
		runs++;
	});
	await waitFor(
		() => runs >= 1,
		(value) => value,
	);
	expect(runs).toBe(1);

	rendition.set(
		config({
			bitrate: 2_000_000,
			enabled: false,
			codedWidth: 1280,
			codedHeight: 720,
			framerate: 30,
			jitter: 33,
		}),
	);
	// Metadata alone should leave the playback identity unchanged.
	await yieldNow();
	expect(runs).toBe(1);

	rendition.set(config({ codec: "avc1.640028" }));
	await waitFor(
		() => runs >= 2,
		(value) => value,
	);
	expect(runs).toBe(2);

	root.close();
});

test("a track that finishes keeps its playback identity", () => {
	expect(playbackIdentity(config({ start: 0, end: 90_000, timescale: 90_000 }))).toEqual(playbackIdentity(config()));
});

test("routing and decoder inputs change the playback identity", () => {
	const base = playbackIdentity(config());

	expect(playbackIdentity(config({ broadcast: "../source" }))).not.toEqual(base);
	expect(playbackIdentity(config({ description: "0164001f" }))).not.toEqual(base);
	expect(playbackIdentity(config({ container: { kind: "loc" } }))).not.toEqual(base);
	expect(playbackIdentity(config({ displayAspectWidth: 16, displayAspectHeight: 9 }))).not.toEqual(base);
	expect(playbackIdentity(config({ optimizeForLatency: false }))).not.toEqual(base);
	expect(playbackIdentity(config({ interlaced: true }))).not.toEqual(base);
});
