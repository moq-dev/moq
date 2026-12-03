import { expect, test } from "bun:test";
import { Path } from "@moq/net";
import { checkResolvable, encode, RootSchema } from "./root.ts";

const fixture = await Bun.file(
	new URL("../../../../rs/hang/fixtures/catalog-composition.json", import.meta.url),
).json();

test("reads the shared mix and checks every source against the reader's root", () => {
	const catalog = RootSchema.parse(fixture);
	expect(catalog.composition?.sources?.guest.offset).toBe(-1500);
	expect(catalog.composition?.pictures?.map((p) => p.source)).toEqual(["guest", "guest"]);
	expect(RootSchema.parse(encode(catalog))).toEqual(catalog);
	expect(checkResolvable(catalog, Path.from("show/composition"))).toBe(catalog);
	expect(() => checkResolvable(catalog, Path.from("composition"))).toThrow();
});

test("an unknown composition version leaves the main renditions playable", () => {
	const future = RootSchema.parse({ ...fixture, composition: { version: 3, sources: false } });
	expect(future.composition).toBeUndefined();
	expect(future.video).toEqual(RootSchema.parse(fixture).video);
});
