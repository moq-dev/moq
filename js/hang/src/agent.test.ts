import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { CatalogSchema, MeasurementSchema, RecordSchema } from "./agent.ts";
import { RootSchema } from "./catalog/root.ts";

const fixture = JSON.parse(readFileSync(new URL("../../../rs/hang/fixtures/agent.json", import.meta.url), "utf8"));

test("Rust and TypeScript use the same agent catalog and records", () => {
	for (const value of fixture.catalogs) {
		expect(JSON.parse(JSON.stringify(CatalogSchema.parse(value)))).toEqual(value);
		expect(RootSchema.parse(value)).toEqual(value);
	}
	for (const value of fixture.events) expect(RecordSchema.parse(value)).toEqual(value);
	for (const value of fixture.timeline) expect(MeasurementSchema.parse(value)).toEqual(value);
	for (const value of fixture.invalidEvents) expect(RecordSchema.safeParse(value).success).toBe(false);
	for (const value of fixture.invalidTimeline) expect(MeasurementSchema.safeParse(value).success).toBe(false);
});

test("a future agent section leaves base catalog tracks readable", () => {
	const catalog = CatalogSchema.parse(fixture.futureCatalog);
	expect(catalog.agent).toBeUndefined();
	expect(catalog.audio?.renditions.voice?.codec).toBe("opus");
	expect(() => CatalogSchema.parse({ agent: { version: 1, channels: [] } })).toThrow();
});
